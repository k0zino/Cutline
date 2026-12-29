//! A02 / R05 job lifecycle and cancellation boundaries for MCP.
//!
//! Deterministic cases use an in-process `McpServer` with an injected
//! `ToolHandler` and channels/oneshot gates to pin the exact stage (queued,
//! running/cancelled, EOF shutdown). No test guesses a stage with a fixed
//! sleep; polling only waits on an observable state transition with a hard
//! deadline. Every real child process is wrapped in a kill-on-drop guard and
//! every wait has a total timeout.
//!
//! Contract: docs/alpha/CONTRACTS.md K3 and VERIFY.md R05. Windows that cannot
//! be pinned without product sync points are documented in the A02 report for
//! B05 instead of being approximated by sleeps here.

use std::{
    cell::Cell,
    collections::BTreeMap,
    fs,
    io::{BufRead as _, BufReader, Read as _, Write as _},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::{
        Arc,
        Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use cutline::{
    mcp::{
        ApplicationHandler, DEFAULT_MAX_INPUT_LINE_BYTES, DEFAULT_MAX_JOB_RESULT_BYTES,
        DEFAULT_MAX_JOBS, DEFAULT_MAX_OUTPUT_BYTES, McpServer, ToolCall, ToolError, ToolFuture,
        ToolHandler, TransportConfig,
        jobs::JobManager,
        tools::{PrepareJobFuture, ProjectTaskAction, TaskSampleTarget},
    },
    session::publish::sha256_hex,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader as AsyncBufReader};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const TEST_DEADLINE: Duration = Duration::from_secs(20);

/// Serializes the appended B05 lifecycle tests (and real child spawns) inside
/// this test binary to avoid cross-test subprocess-fork fd inheritance of
/// another test's in-process Store `.lock` file (see `spawn_with_env`).
static R05_SERIAL: StdMutex<()> = StdMutex::new(());
thread_local! {
    static R05_HOLDS_SERIAL: Cell<bool> = const { Cell::new(false) };
}

struct R05SerialGuard {
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl Drop for R05SerialGuard {
    fn drop(&mut self) {
        R05_HOLDS_SERIAL.with(|held| held.set(false));
    }
}

fn r05_serial_guard() -> R05SerialGuard {
    let guard = R05_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    R05_HOLDS_SERIAL.with(|held| held.set(true));
    R05SerialGuard { _guard: guard }
}

fn r05_spawn_serial_guard() -> Option<R05SerialGuard> {
    if R05_HOLDS_SERIAL.with(|held| held.get()) {
        None
    } else {
        Some(r05_serial_guard())
    }
}
const RECV_DEADLINE: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// In-process duplex client
// ---------------------------------------------------------------------------

struct AsyncClient {
    writer: tokio::io::DuplexStream,
    reader: AsyncBufReader<tokio::io::DuplexStream>,
}

impl AsyncClient {
    async fn send_value(&mut self, value: &Value) {
        let mut line = serde_json::to_vec(value).expect("serialize request");
        line.push(b'\n');
        self.send_raw(&line).await;
    }

    async fn send_raw(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).await.expect("write duplex");
        self.writer.flush().await.expect("flush duplex");
    }

    async fn recv(&mut self) -> Value {
        let mut line = String::new();
        let read = tokio::time::timeout(RECV_DEADLINE, self.reader.read_line(&mut line))
            .await
            .expect("timed out waiting for in-process MCP response")
            .expect("read in-process MCP line");
        assert!(read > 0, "unexpected EOF from in-process MCP server");
        serde_json::from_str(line.trim_end())
            .unwrap_or_else(|error| panic!("in-process MCP line not JSON ({error}): {line:?}"))
    }
}

fn start_in_process(
    server: Arc<McpServer>,
) -> (AsyncClient, tokio::task::JoinHandle<anyhow::Result<()>>) {
    let (client_writer, server_reader) = tokio::io::duplex(64 * 1024);
    let (server_writer, client_reader) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(async move { server.serve(server_reader, server_writer, false).await });
    let client = AsyncClient {
        writer: client_writer,
        reader: AsyncBufReader::new(client_reader),
    };
    (client, handle)
}

fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

async fn rpc_call(client: &mut AsyncClient, id: u64, method: &str, params: Value) -> Value {
    client.send_value(&request(id, method, params)).await;
    let response = client.recv().await;
    assert_eq!(response["id"], json!(id), "unexpected response id: {response}");
    response
}

fn parse_tool_result(response: &Value) -> (bool, Value) {
    let result = &response["result"];
    let is_error = result["isError"].as_bool().expect("tools/call isError");
    let text = result["content"][0]["text"].as_str().expect("tool text block");
    let payload: Value = serde_json::from_str(text).expect("tool text JSON");
    (is_error, payload)
}

async fn tool_call(client: &mut AsyncClient, id: u64, name: &str, arguments: Value) -> (bool, Value) {
    let response = rpc_call(client, id, "tools/call", json!({"name": name, "arguments": arguments})).await;
    assert!(
        response.get("error").is_none(),
        "expected tool result, got JSON-RPC error: {response}"
    );
    parse_tool_result(&response)
}

async fn wait_in_flight(server: &Arc<McpServer>, expected: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while server.in_flight_count() != expected && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(
        server.in_flight_count(),
        expected,
        "unexpected in-flight count; expected {expected}"
    );
}

async fn wait_terminal(client: &mut AsyncClient, next_id: &mut u64, job_id: &str) -> Value {
    let deadline = tokio::time::Instant::now() + RECV_DEADLINE;
    loop {
        let id = *next_id;
        *next_id += 1;
        let (is_error, status) = tool_call(client, id, "job_status", json!({"job_id": job_id})).await;
        assert!(!is_error, "job_status failed: {status}");
        assert_eq!(status["job_id"], job_id);
        if matches!(status["state"].as_str(), Some("completed" | "failed" | "cancelled")) {
            return status;
        }
        assert!(matches!(status["state"].as_str(), Some("queued" | "running")));
        assert!(status["finished_at"].is_null(), "active job must not have finished_at: {status}");
        assert!(
            tokio::time::Instant::now() < deadline,
            "job {job_id} did not reach terminal state before deadline: {status}"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

async fn submit_job(
    client: &mut AsyncClient,
    id: u64,
    tool: &str,
    arguments: Value,
) -> (Value, String) {
    let (is_error, initial) = tool_call(client, id, tool, arguments).await;
    assert!(!is_error, "job submission failed: {initial}");
    assert_eq!(initial["ok"], true);
    assert_eq!(initial["tool"], tool);
    assert!(initial["created_at"].is_u64());
    assert!(initial["result"].is_null());
    assert!(initial["error"].is_null());
    let state = initial["state"].as_str().expect("job state");
    assert!(
        matches!(state, "queued" | "running"),
        "initial job state must be active: {initial}"
    );
    let job_id = initial["job_id"].as_str().expect("job_id").to_string();
    Uuid::parse_str(&job_id).expect("job_id UUID");
    (initial, job_id)
}

async fn submit_limit_job(
    client: &mut AsyncClient,
    next_id: &mut u64,
    folder: &str,
) -> (bool, Value) {
    let id = *next_id;
    *next_id += 1;
    tool_call(
        client,
        id,
        "export_timeline",
        json!({"folder": folder, "format": "srt", "job": true}),
    )
    .await
}

// ---------------------------------------------------------------------------
// Controlled handlers
// ---------------------------------------------------------------------------

/// Slow handler that reports exact handler start and cancellation observation.
struct LifecycleHandler {
    started: tokio::sync::mpsc::UnboundedSender<String>,
    cancelled: tokio::sync::mpsc::UnboundedSender<String>,
}

impl ToolHandler for LifecycleHandler {
    fn call<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> ToolFuture<'a> {
        let started = self.started.clone();
        let cancelled = self.cancelled.clone();
        Box::pin(async move {
            match call {
                ToolCall::ExportTimeline { folder, job, .. } => {
                    assert!(!job, "server must strip job=true before invoking the handler");
                    match folder.as_str() {
                        "fast" => Ok(json!({"ok": true, "marker": "fast-completed"})),
                        "fail" => Err(ToolError::new("action_failed", "injected job failure")),
                        _ => {
                            let _ = started.send("export".into());
                            cancel.cancelled().await;
                            let _ = cancelled.send("export".into());
                            // Return a late success to verify JobManager discards it after cancel.
                            Ok(json!({"late": "must-not-be-stored"}))
                        }
                    }
                }
                ToolCall::ProjectTask { job, .. } => {
                    assert!(!job, "server must strip job=true before invoking the handler");
                    let _ = started.send("project_task".into());
                    cancel.cancelled().await;
                    let _ = cancelled.send("project_task".into());
                    Ok(json!({"late": "must-not-be-stored"}))
                }
                ToolCall::InspectProject { .. } => {
                    let _ = started.send("inspect".into());
                    cancel.cancelled().await;
                    let _ = cancelled.send("inspect".into());
                    Err(ToolError::cancelled())
                }
                other => Err(ToolError::new("unexpected", format!("unexpected tool call: {other:?}"))),
            }
        })
    }
}

struct LimitHandler;

impl ToolHandler for LimitHandler {
    fn call<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> ToolFuture<'a> {
        Box::pin(async move {
            match call {
                ToolCall::ExportTimeline { folder, job, .. } => {
                    assert!(!job, "server must strip job=true before invoking the handler");
                    match folder.as_str() {
                        "slow" => {
                            cancel.cancelled().await;
                            Err(ToolError::cancelled())
                        }
                        "large" => Ok(json!({"blob": "x".repeat(2048)})),
                        _ => Ok(json!({"ok": true, "small": true})),
                    }
                }
                other => Err(ToolError::new("unexpected", format!("unexpected tool call: {other:?}"))),
            }
        })
    }
}

/// Holds a shared gate inside an async job so EOF must abort the job before a
/// queued inline request can finish.
struct GateHandler {
    gate: Arc<tokio::sync::Mutex<()>>,
    job_started: tokio::sync::mpsc::UnboundedSender<()>,
    inspect_done: tokio::sync::mpsc::UnboundedSender<()>,
}

impl ToolHandler for GateHandler {
    fn call<'a>(&'a self, call: ToolCall, _cancel: CancellationToken) -> ToolFuture<'a> {
        let gate = self.gate.clone();
        let job_started = self.job_started.clone();
        let inspect_done = self.inspect_done.clone();
        Box::pin(async move {
            match call {
                ToolCall::ExportTimeline { job, .. } => {
                    assert!(!job, "server must strip job=true before invoking the handler");
                    let _guard = gate.lock().await;
                    let _ = job_started.send(());
                    std::future::pending::<Result<Value, ToolError>>().await
                }
                ToolCall::InspectProject { .. } => {
                    let _guard = gate.lock().await;
                    let _ = inspect_done.send(());
                    Ok(json!({
                        "ok": true,
                        "command": "inspect",
                        "project": {},
                        "data_dir": "/tmp",
                        "summary": "ok",
                        "content": {}
                    }))
                }
                other => Err(ToolError::new("unexpected", format!("unexpected tool call: {other:?}"))),
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Test 1: deterministic JobManager queued cancel + running cancel late result
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn job_manager_queued_cancel_never_invokes_backend_and_running_cancel_discards_late_result() {
    tokio::time::timeout(TEST_DEADLINE, async {
    let manager = Arc::new(JobManager::new());
    let backend_called = Arc::new(AtomicBool::new(false));
    let called_for_job = backend_called.clone();
    let initial = manager
        .submit("test_tool", move |_cancel| {
            let called = called_for_job.clone();
            async move {
                called.store(true, Ordering::SeqCst);
                Ok(json!({"ran": true}))
            }
        })
        .expect("submit queued job");
    let queued_id = initial["job_id"].as_str().expect("job id").to_string();
    assert_eq!(initial["state"], "queued", "fresh submission is observed as queued");
    assert!(initial["started_at"].is_null());
    assert!(initial["finished_at"].is_null());

    // Cancel synchronously before yielding to the scheduler: the spawned task
    // cannot have started, so the backend closure must never run.
    let cancelled = manager.cancel(&queued_id).expect("cancel queued job");
    assert_eq!(cancelled["state"], "cancelled");
    assert!(cancelled["started_at"].is_null(), "queued cancel has no started_at");
    let finished_at = cancelled["finished_at"].clone();
    assert!(finished_at.is_u64(), "queued cancel must stamp finished_at");
    assert!(cancelled["result"].is_null());
    assert!(cancelled["error"].is_null());
    let repeated = manager.cancel(&queued_id).expect("repeat queued cancel");
    assert_eq!(repeated["state"], "cancelled");
    assert_eq!(repeated["finished_at"], finished_at, "repeat cancel must keep finished_at");

    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(
        !backend_called.load(Ordering::SeqCst),
        "cancelling a queued job must prevent any backend invocation"
    );
    let status = manager.status(&queued_id).expect("cancelled queued job still queryable");
    assert_eq!(status["state"], "cancelled");
    assert!(status["result"].is_null());
    assert!(status["error"].is_null());
    assert_eq!(status["finished_at"], finished_at);

    // Running job: cancel marks cancelled, then a late Ok result is discarded.
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let mut started_tx = Some(started_tx);
    let mut release_rx = Some(release_rx);
    let mut done_tx = Some(done_tx);
    let running = manager
        .submit("running_tool", move |_cancel| async move {
            if let Some(tx) = started_tx.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = release_rx.take() {
                let _ = rx.await;
            }
            if let Some(tx) = done_tx.take() {
                let _ = tx.send(());
            }
            Ok(json!({"late": "must-not-be-stored"}))
        })
        .expect("submit running job");
    let running_id = running["job_id"].as_str().expect("job id").to_string();
    started_rx.await.expect("job started");
    let running_status = manager.status(&running_id).expect("running status");
    assert_eq!(running_status["state"], "running");
    assert!(running_status["started_at"].is_u64());
    assert!(running_status["finished_at"].is_null());

    let cancelled_running = manager.cancel(&running_id).expect("cancel running job");
    assert_eq!(cancelled_running["state"], "cancelled");
    let running_finished_at = cancelled_running["finished_at"].clone();
    assert!(running_finished_at.is_u64());
    assert_eq!(cancelled_running["started_at"], running_status["started_at"]);
    let repeated_running = manager.cancel(&running_id).expect("repeat running cancel");
    assert_eq!(repeated_running["finished_at"], running_finished_at);

    release_tx.send(()).expect("release handler");
    done_rx.await.expect("handler reached return");
    // The handler's Ok return happens in the same poll as done_tx.send, so the
    // JobManager has already discarded it once done_rx wakes this test.
    tokio::task::yield_now().await;
    let after = manager.status(&running_id).expect("status after late result");
    assert_eq!(after["state"], "cancelled");
    assert_eq!(after["finished_at"], running_finished_at);
    assert!(after["result"].is_null(), "late result must not be stored: {after}");
    assert!(after["error"].is_null());
    assert!(manager.status(&Uuid::new_v4().to_string()).is_none());
    })
    .await
    .expect("test exceeded total deadline");
}

// ---------------------------------------------------------------------------
// Test 2: MCP job_status / job_cancel lifecycle and idempotency
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_job_status_cancel_idempotency_completed_failed_and_unknown() {
    tokio::time::timeout(TEST_DEADLINE, async {
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (cancelled_tx, mut cancelled_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let handler = Arc::new(LifecycleHandler { started: started_tx, cancelled: cancelled_tx });
        let server = Arc::new(McpServer::with_handler(handler));
        let (mut client, handle) = start_in_process(server.clone());

        let init = rpc_call(
            &mut client,
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "a02-jobs", "version": "0"}}),
        )
        .await;
        assert_eq!(init["result"]["serverInfo"]["name"], "cutline");
        let mut next_id = 2u64;

        // project_task export job=true enters the same job table and handler path.
        let (initial, job_id) = submit_job(
            &mut client,
            next_id,
            "project_task",
            json!({"folder": "/slow", "action": "export", "job": true, "input": {"format": "srt"}}),
        )
        .await;
        next_id += 1;
        assert_eq!(initial["command"], "project.task");
        let started = tokio::time::timeout(Duration::from_secs(3), started_rx.recv())
            .await
            .expect("timeout waiting for project_task job start")
            .expect("started message");
        assert_eq!(started, "project_task");

        let (is_error, status) = tool_call(&mut client, next_id, "job_status", json!({"job_id": job_id})).await;
        next_id += 1;
        assert!(!is_error);
        assert_eq!(status["ok"], true);
        assert_eq!(status["command"], "job.status");
        assert_eq!(status["state"], "running");
        assert!(status["started_at"].is_u64());
        assert!(status["finished_at"].is_null());
        assert!(status["result"].is_null());
        assert!(status["error"].is_null());

        let (is_error, cancelled) = tool_call(&mut client, next_id, "job_cancel", json!({"job_id": job_id})).await;
        next_id += 1;
        assert!(!is_error);
        assert_eq!(cancelled["command"], "job.cancel");
        assert_eq!(cancelled["state"], "cancelled");
        let finished_at = cancelled["finished_at"].clone();
        assert!(finished_at.is_u64());
        assert!(cancelled["result"].is_null());
        assert!(cancelled["error"].is_null());

        let observed = tokio::time::timeout(Duration::from_secs(3), cancelled_rx.recv())
            .await
            .expect("timeout waiting for handler cancellation")
            .expect("cancelled message");
        assert_eq!(observed, "project_task");

        let (_, repeat) = tool_call(&mut client, next_id, "job_cancel", json!({"job_id": job_id})).await;
        next_id += 1;
        assert_eq!(repeat["state"], "cancelled");
        assert_eq!(repeat["finished_at"], finished_at);
        assert!(repeat["result"].is_null());
        let (_, after) = tool_call(&mut client, next_id, "job_status", json!({"job_id": job_id})).await;
        next_id += 1;
        assert_eq!(after["state"], "cancelled");
        assert_eq!(after["finished_at"], finished_at);
        assert!(after["result"].is_null(), "late handler result must be discarded");

        // Completed export job keeps result and finished_at when cancelled.
        let (_, fast_id) = submit_job(
            &mut client,
            next_id,
            "export_timeline",
            json!({"folder": "fast", "format": "srt", "job": true}),
        )
        .await;
        next_id += 1;
        let completed = wait_terminal(&mut client, &mut next_id, &fast_id).await;
        assert_eq!(completed["state"], "completed");
        assert_eq!(completed["result"]["marker"], "fast-completed");
        let completed_finished = completed["finished_at"].clone();
        let (_, cancel_completed) =
            tool_call(&mut client, next_id, "job_cancel", json!({"job_id": fast_id})).await;
        next_id += 1;
        assert_eq!(cancel_completed["state"], "completed");
        assert_eq!(cancel_completed["finished_at"], completed_finished);
        assert_eq!(cancel_completed["result"]["marker"], "fast-completed");

        // Failed export job keeps structured error and finished_at when cancelled.
        let (_, fail_id) = submit_job(
            &mut client,
            next_id,
            "export_timeline",
            json!({"folder": "fail", "format": "srt", "job": true}),
        )
        .await;
        next_id += 1;
        let failed = wait_terminal(&mut client, &mut next_id, &fail_id).await;
        assert_eq!(failed["state"], "failed");
        assert_eq!(failed["error"]["code"], "action_failed");
        assert!(failed["result"].is_null());
        let failed_finished = failed["finished_at"].clone();
        let (_, cancel_failed) = tool_call(&mut client, next_id, "job_cancel", json!({"job_id": fail_id})).await;
        next_id += 1;
        assert_eq!(cancel_failed["state"], "failed");
        assert_eq!(cancel_failed["finished_at"], failed_finished);
        assert_eq!(cancel_failed["error"]["code"], "action_failed");

        // Unknown jobs are business errors (isError), not JSON-RPC errors.
        let missing = Uuid::new_v4().to_string();
        for (offset, tool) in ["job_status", "job_cancel"].into_iter().enumerate() {
            let id = next_id + offset as u64;
            let response = rpc_call(
                &mut client,
                id,
                "tools/call",
                json!({"name": tool, "arguments": {"job_id": missing}}),
            )
            .await;
            assert!(response.get("error").is_none(), "unknown job must be business error: {response}");
            let (is_error, payload) = parse_tool_result(&response);
            assert!(is_error);
            assert_eq!(payload["error"]["code"], "job_not_found");
            assert!(payload["error"]["message"].as_str().is_some_and(|m| !m.is_empty()));
        }
        next_id += 2;

        // Malformed UUID is a JSON-RPC -32602 parameter error.
        let bad = rpc_call(
            &mut client,
            next_id,
            "tools/call",
            json!({"name": "job_cancel", "arguments": {"job_id": "not-a-uuid"}}),
        )
        .await;
        assert_eq!(bad["error"]["code"], -32602, "malformed job_id must be -32602: {bad}");
        next_id += 1;

        // project_task action job_status/job_cancel route to the same job layer.
        let (is_error, nested) = tool_call(
            &mut client,
            next_id,
            "project_task",
            json!({"folder": "/slow", "action": "job_status", "input": {"job_id": job_id}}),
        )
        .await;
        assert!(!is_error, "project_task job_status failed: {nested}");
        assert_eq!(nested["state"], "cancelled");
        assert_eq!(nested["finished_at"], finished_at);

        drop(client);
        let served = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("timeout awaiting in-process EOF")
            .expect("server join");
        assert!(served.is_ok(), "server should exit cleanly: {served:?}");
        assert_eq!(server.in_flight_count(), 0);
    })
    .await
    .expect("test exceeded total deadline");
}

// ---------------------------------------------------------------------------
// Test 3: protocol cancellation notification vs job cancellation
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protocol_cancel_notification_cancels_inline_request_but_not_job_id() {
    tokio::time::timeout(TEST_DEADLINE, async {
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (cancelled_tx, mut cancelled_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let handler = Arc::new(LifecycleHandler { started: started_tx, cancelled: cancelled_tx });
        let server = Arc::new(McpServer::with_handler(handler));
        let (mut client, handle) = start_in_process(server.clone());
        let init = rpc_call(
            &mut client,
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "a02-cancel", "version": "0"}}),
        )
        .await;
        assert_eq!(init["result"]["serverInfo"]["name"], "cutline");

        // Submit a slow job; its request id returns immediately. A cancel
        // notification targeting that request id must not cancel the job.
        let (_, job_id) = submit_job(
            &mut client,
            10,
            "export_timeline",
            json!({"folder": "/slow", "format": "srt", "job": true}),
        )
        .await;
        let started = tokio::time::timeout(Duration::from_secs(3), started_rx.recv())
            .await
            .expect("timeout waiting for job start")
            .expect("started");
        assert_eq!(started, "export");
        client.send_value(&request(11, "ping", json!({}))).await;
        assert_eq!(client.recv().await["result"], json!({}));

        client
            .send_value(&notification("notifications/cancelled", json!({"requestId": 10, "reason": "cancel response id"})))
            .await;
        // Notification only: next response is ping 12, and job stays running.
        let ping = rpc_call(&mut client, 12, "ping", json!({})).await;
        assert_eq!(ping["result"], json!({}));
        let (is_error, status) = tool_call(&mut client, 13, "job_status", json!({"job_id": job_id})).await;
        assert!(!is_error);
        assert_eq!(status["state"], "running", "protocol cancel request id must not cancel job: {status}");

        // Explicit job_cancel still works.
        let (_, cancelled) = tool_call(&mut client, 14, "job_cancel", json!({"job_id": job_id})).await;
        assert_eq!(cancelled["state"], "cancelled");
        let observed = tokio::time::timeout(Duration::from_secs(3), cancelled_rx.recv())
            .await
            .expect("timeout waiting for job handler cancel")
            .expect("cancelled");
        assert_eq!(observed, "export");

        // Inline slow request: notifications/cancelled suppresses its response
        // and cancellation reaches the handler.
        client
            .send_value(&request(
                20,
                "tools/call",
                json!({"name": "inspect_project", "arguments": {"folder": "/slow-inline"}}),
            ))
            .await;
        let started = tokio::time::timeout(Duration::from_secs(3), started_rx.recv())
            .await
            .expect("timeout waiting for inline start")
            .expect("started");
        assert_eq!(started, "inspect");
        client
            .send_value(&notification("notifications/cancelled", json!({"requestId": 20, "reason": "test"})))
            .await;
        let observed = tokio::time::timeout(Duration::from_secs(3), cancelled_rx.recv())
            .await
            .expect("timeout waiting for inline handler cancel")
            .expect("cancelled");
        assert_eq!(observed, "inspect");
        wait_in_flight(&server, 0).await;

        // Unknown protocol cancel notification is ignored and emits no response.
        client
            .send_value(&notification("notifications/cancelled", json!({"requestId": 9999})))
            .await;
        let ping = rpc_call(&mut client, 21, "ping", json!({})).await;
        assert_eq!(ping["result"], json!({}));

        drop(client);
        let served = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("timeout awaiting EOF")
            .expect("server join");
        assert!(served.is_ok(), "server should exit cleanly: {served:?}");
        assert_eq!(server.in_flight_count(), 0);
    })
    .await
    .expect("test exceeded total deadline");
}

// ---------------------------------------------------------------------------
// Test 4: job table limit and oversized result through MCP
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_table_limit_result_too_large_and_terminal_eviction_are_structured() {
    assert_eq!(DEFAULT_MAX_JOBS, 64);
    assert_eq!(DEFAULT_MAX_JOB_RESULT_BYTES, 8 * 1024 * 1024);
    tokio::time::timeout(TEST_DEADLINE, async {
        let config = TransportConfig {
            max_input_line_bytes: 4096,
            max_output_bytes: 8192,
            max_job_result_bytes: 512,
            max_jobs: 2,
        };
        let server = Arc::new(McpServer::with_handler_and_config(Arc::new(LimitHandler), config));
        let (mut client, handle) = start_in_process(server.clone());
        let _ = rpc_call(
            &mut client,
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "a02-limits", "version": "0"}}),
        )
        .await;
        let mut next_id = 2u64;

        // Oversized result becomes failed/result_too_large, never stored.
        let (is_error, large_initial) = submit_limit_job(&mut client, &mut next_id, "large").await;
        assert!(!is_error, "large job submit failed: {large_initial}");
        let large_id = large_initial["job_id"].as_str().expect("job id").to_string();
        let large_status = wait_terminal(&mut client, &mut next_id, &large_id).await;
        assert_eq!(large_status["state"], "failed");
        assert_eq!(large_status["error"]["code"], "result_too_large");
        assert!(large_status["result"].is_null());
        assert!(large_status["finished_at"].is_u64());

        // Fill the two-slot table with active jobs; next submission is rejected.
        let (_, slow1_initial) = submit_limit_job(&mut client, &mut next_id, "slow").await;
        let slow1_id = slow1_initial["job_id"].as_str().expect("job id").to_string();
        let (_, slow2_initial) = submit_limit_job(&mut client, &mut next_id, "slow").await;
        let slow2_id = slow2_initial["job_id"].as_str().expect("job id").to_string();
        let (is_error, rejected) = submit_limit_job(&mut client, &mut next_id, "/rejected").await;
        assert!(is_error, "all-active job table must reject new job: {rejected}");
        assert_eq!(rejected["error"]["code"], "job_limit_exceeded");
        for active_id in [&slow1_id, &slow2_id] {
            let (is_error, status) = tool_call(
                &mut client,
                next_id,
                "job_status",
                json!({"job_id": active_id}),
            )
            .await;
            next_id += 1;
            assert!(!is_error);
            assert!(
                matches!(status["state"].as_str(), Some("queued" | "running")),
                "active job must not be evicted: {status}"
            );
        }

        for slow_id in [&slow1_id, &slow2_id] {
            let (is_error, cancelled) =
                tool_call(&mut client, next_id, "job_cancel", json!({"job_id": slow_id})).await;
            next_id += 1;
            assert!(!is_error);
            assert_eq!(cancelled["state"], "cancelled");
        }

        // A new submission is accepted; oldest terminal entry (large) is evicted.
        let (is_error, replacement) = submit_limit_job(&mut client, &mut next_id, "/replacement").await;
        assert!(!is_error, "terminal eviction should free capacity: {replacement}");
        let replacement_id = replacement["job_id"].as_str().expect("job id").to_string();
        let replacement_status = wait_terminal(&mut client, &mut next_id, &replacement_id).await;
        assert_eq!(replacement_status["state"], "completed");

        let (is_error, evicted) =
            tool_call(&mut client, next_id, "job_status", json!({"job_id": large_id})).await;
        assert!(is_error, "oldest terminal job must be evicted: {evicted}");
        assert_eq!(evicted["error"]["code"], "job_not_found");

        drop(client);
        let served = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("timeout awaiting EOF")
            .expect("server join");
        assert!(served.is_ok(), "server should exit cleanly: {served:?}");
    })
    .await
    .expect("test exceeded total deadline");
}

// ---------------------------------------------------------------------------
// Test 5: EOF cancels controlled active job and drains queued request
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eof_shutdown_cancels_active_job_and_releases_queued_request() {
    tokio::time::timeout(TEST_DEADLINE, async {
        let (job_started_tx, mut job_started_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (inspect_done_tx, mut inspect_done_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let handler = Arc::new(GateHandler {
            gate: Arc::new(tokio::sync::Mutex::new(())),
            job_started: job_started_tx,
            inspect_done: inspect_done_tx,
        });
        let server = Arc::new(McpServer::with_handler(handler));
        let (mut client, handle) = start_in_process(server.clone());

        let (_, job_id) = submit_job(
            &mut client,
            1,
            "export_timeline",
            json!({"folder": "/gate", "format": "srt", "job": true}),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(3), job_started_rx.recv())
            .await
            .expect("timeout waiting for job to acquire gate")
            .expect("job started");

        let (is_error, status) = tool_call(&mut client, 2, "job_status", json!({"job_id": job_id})).await;
        assert!(!is_error);
        assert_eq!(status["state"], "running");
        assert!(status["started_at"].is_u64());
        assert!(status["finished_at"].is_null());

        // Queue an inline request behind the job's gate.
        client
            .send_value(&request(
                3,
                "tools/call",
                json!({"name": "inspect_project", "arguments": {"folder": "/gate"}}),
            ))
            .await;
        wait_in_flight(&server, 1).await;

        let started = tokio::time::Instant::now();
        drop(client); // EOF
        tokio::time::timeout(Duration::from_secs(3), inspect_done_rx.recv())
            .await
            .expect("queued inspect request did not acquire gate after job abort")
            .expect("inspect done");
        let served = tokio::time::timeout(Duration::from_secs(3), handle)
            .await
            .expect("EOF did not finish promptly while job held gate")
            .expect("server join");
        assert!(served.is_ok(), "server should exit cleanly: {served:?}");
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(server.in_flight_count(), 0);

        let job = server.job_status(&job_id).expect("cancelled job remains queryable in-process");
        assert_eq!(job["state"], "cancelled");
        assert!(job["started_at"].is_u64());
        assert!(job["finished_at"].is_u64());
        assert!(job["result"].is_null());
        assert!(job["error"].is_null());
    })
    .await
    .expect("test exceeded total deadline");
}

// ---------------------------------------------------------------------------
// Test 6: real child process EOF, restart isolation and always-reaped child
// ---------------------------------------------------------------------------

struct ChildGuard {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    stdout_thread: Option<thread::JoinHandle<Vec<String>>>,
    stderr_thread: Option<thread::JoinHandle<String>>,
    deadline: Instant,
}

impl ChildGuard {
    fn spawn(data: &Path) -> Self {
        Self::spawn_with_env(data, &[])
    }

    fn spawn_with_env(data: &Path, extra_env: &[(&str, &str)]) -> Self {
        // Serialize child process spawn against tests in this binary that open
        // in-process Stores. Store `.lock` files are O_CLOEXEC, but a
        // concurrent fork before exec transiently inherits every process fd
        // (including another test's Store lock), which made parallel test runs
        // observe spurious `store_locked`. Production uses one server process.
        let _serial = r05_spawn_serial_guard();
        let mut command = Command::new(env!("CARGO_BIN_EXE_cutline"));
        for key in [
            "CUTLINE_URL",
            "CUTLINE_INTERNAL_TOKEN",
            "CUTLINE_PROJECT_ID",
            "CUTLINE_DATA",
            "CUTLINE_PORT",
            "OPENAI_API_KEY",
        ] {
            command.env_remove(key);
        }
        for (key, value) in extra_env {
            command.env(key, value);
        }
        command
            .args(["mcp", "serve", "--data"])
            .arg(data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn cutline mcp serve");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let mut stderr = child.stderr.take().expect("stderr");
        let (tx, lines) = mpsc::channel();
        let stdout_thread = thread::spawn(move || {
            let mut collected = Vec::new();
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end_matches(['\n', '\r']).to_string();
                        collected.push(trimmed.clone());
                        let _ = tx.send(trimmed);
                    }
                }
            }
            collected
        });
        let stderr_thread = thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        Self {
            child: Some(child),
            stdin: Some(stdin),
            lines,
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
            deadline: Instant::now() + TEST_DEADLINE,
        }
    }

    fn send_value(&mut self, value: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{value}").expect("write line");
        stdin.flush().expect("flush line");
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        let remaining = self
            .deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_else(|| panic!("test exceeded total deadline"));
        self.send_value(&request(id, method, params));
        let line = self
            .lines
            .recv_timeout(remaining.min(RECV_DEADLINE))
            .expect("timed out waiting for child response");
        let response: Value = serde_json::from_str(&line).expect("stdout JSON");
        assert_eq!(response["id"], json!(id), "response id mismatch: {response}");
        response
    }

    fn finish(mut self) -> (ExitStatus, Vec<String>, String) {
        drop(self.stdin.take());
        let child = self.child.as_mut().expect("child present");
        let deadline = self.deadline;
        let status = loop {
            match child.try_wait().expect("try_wait") {
                Some(status) => break status,
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("child did not exit before total deadline");
                }
                None => thread::sleep(Duration::from_millis(10)),
            }
        };
        self.child = None;
        let lines = self.stdout_thread.take().expect("stdout thread").join().expect("join");
        let stderr = self.stderr_thread.take().expect("stderr thread").join().expect("join");
        (status, lines, stderr)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if let Some(child) = self.child.as_mut() {
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

#[tokio::test]
async fn real_stdio_eof_exits_cleanly_and_restart_does_not_expose_old_job_id() {
    tokio::time::timeout(TEST_DEADLINE, async {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 EOF #1 100%");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let data = temp.path().join("data EOF #1");
        let folder = workspace.canonicalize().expect("canon workspace").to_str().unwrap().to_string();

        let mut first = ChildGuard::spawn(&data);
        let init = first.request(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "a02-eof", "version": "0"}}),
        );
        assert_eq!(init["result"]["serverInfo"]["name"], "cutline");
        let list = first.request(2, "tools/list", json!({}));
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "project_open",
                "project_locate",
                "inspect_project",
                "export_timeline",
                "project_task",
                "job_status",
                "job_cancel"
            ],
            "top-level tool list must stay at seven tools"
        );
        let opened = first.request(
            3,
            "tools/call",
            json!({"name": "project_task", "arguments": {"folder": folder, "action": "open"}}),
        );
        assert!(opened.get("error").is_none(), "open failed: {opened}");
        let submitted = first.request(
            4,
            "tools/call",
            json!({
                "name": "export_timeline",
                "arguments": {"folder": folder, "format": "srt", "version": "v1", "job": true}
            }),
        );
        let result = &submitted["result"];
        assert_eq!(result["isError"], false, "job submission failed: {submitted}");
        let payload: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        let job_id = payload["job_id"].as_str().expect("job id").to_string();

        // Close stdin immediately; EOF must terminate the server cleanly within
        // the deadline and never leave JSON diagnostics on stdout.
        let (status, lines, stderr) = first.finish();
        assert!(status.success(), "server failed on EOF: {status:?}; stderr={stderr}");
        assert!(stderr.is_empty(), "default stderr must stay quiet: {stderr:?}");
        for line in &lines {
            let value: Value = serde_json::from_str(line).unwrap_or_else(|error| panic!("stdout not JSON ({error}): {line:?}"));
            assert_eq!(value["jsonrpc"], "2.0");
        }

        // New session on the same data must not expose the old session job id.
        let mut second = ChildGuard::spawn(&data);
        let init2 = second.request(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "a02-eof-2", "version": "0"}}),
        );
        assert_eq!(init2["result"]["serverInfo"]["name"], "cutline");
        let lookup = second.request(
            2,
            "tools/call",
            json!({"name": "job_status", "arguments": {"job_id": job_id}}),
        );
        assert!(lookup.get("error").is_none(), "job_status must be a business result: {lookup}");
        let (is_error, payload) = parse_tool_result(&lookup);
        assert!(is_error, "new session must not see old job id: {payload}");
        assert_eq!(payload["error"]["code"], "job_not_found");
        let (status2, lines2, stderr2) = second.finish();
        assert!(status2.success(), "second server failed: {status2:?}; stderr={stderr2}");
        assert!(stderr2.is_empty(), "stderr must stay quiet: {stderr2:?}");
        assert!(lines2.iter().all(|line| serde_json::from_str::<Value>(line).is_ok()));
    })
    .await
    .expect("test exceeded total deadline");
}


// ---------------------------------------------------------------------------
// B05 / R05 extended lifecycle tests (append-only; A02 assertions above intact)
// ---------------------------------------------------------------------------

const R05_DEADLINE: Duration = Duration::from_secs(30);
const R05_STAGE_DEADLINE: Duration = Duration::from_secs(10);

fn r05_folder_arg(workspace: &Path) -> String {
    workspace
        .canonicalize()
        .expect("canonical workspace")
        .to_string_lossy()
        .to_string()
}

fn r05_manifest_path(data: &Path, project_id: &str) -> PathBuf {
    data.join("projects").join(project_id).join("project.json")
}

fn r05_read_manifest(data: &Path, project_id: &str) -> (Vec<u8>, Value) {
    let bytes = fs::read(r05_manifest_path(data, project_id)).expect("read project.json");
    let value: Value = serde_json::from_slice(&bytes).expect("parse project.json");
    (bytes, value)
}

fn r05_snapshot_tree(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, current: &Path, out: &mut BTreeMap<String, String>) {
        let mut entries: Vec<_> = fs::read_dir(current)
            .map(|read| read.flatten().collect())
            .unwrap_or_default();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .expect("relative path")
                .to_string_lossy()
                .replace('\\', "/");
            let metadata = fs::symlink_metadata(&path).expect("symlink metadata");
            if metadata.file_type().is_dir() {
                out.insert(format!("{relative}/"), "dir".to_string());
                walk(root, &path, out);
            } else if metadata.file_type().is_symlink() {
                let target = fs::read_link(&path).expect("read link");
                out.insert(relative, format!("symlink:{}", target.display()));
            } else {
                let bytes = fs::read(&path).expect("read file for tree snapshot");
                out.insert(
                    relative,
                    format!("file:{}:{}", bytes.len(), sha256_hex(&bytes)),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    if root.exists() {
        walk(root, root, &mut out);
    }
    out
}

async fn r05_wait_until<F: FnMut() -> bool>(deadline: tokio::time::Instant, what: &str, mut check: F) {
    loop {
        if check() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn r05_run_command(mut command: Command, label: &str, limit: Duration) -> (ExitStatus, Vec<u8>, Vec<u8>) {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap_or_else(|error| panic!("{label}: spawn failed: {error}"));
    let mut stdout = child.stdout.take().expect("stdout");
    let mut stderr = child.stderr.take().expect("stderr");
    let out_thread = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        bytes
    });
    let err_thread = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        bytes
    });
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait().expect("try_wait command") {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{label}: timed out after {limit:?}");
            }
            None => thread::sleep(Duration::from_millis(10)),
        }
    };
    let stdout = out_thread.join().expect("stdout thread");
    let stderr = err_thread.join().expect("stderr thread");
    (status, stdout, stderr)
}

fn r05_make_clip(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create clip parent");
    }
    let mut command = Command::new("ffmpeg");
    command.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x90:rate=25:duration=2",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=2",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-shortest",
    ]);
    command.arg(path);
    let (status, _, stderr) = r05_run_command(command, "ffmpeg make clip", Duration::from_secs(60));
    assert!(
        status.success(),
        "ffmpeg failed to create synthetic clip: {}",
        String::from_utf8_lossy(&stderr)
    );
}

async fn r05_initialize_in_process(client: &mut AsyncClient) {
    let init = rpc_call(
        client,
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "b05-lifecycle", "version": "0"}
        }),
    )
    .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "cutline");
}

/// Seed a real v1 project through an in-process production server, then stop
/// that server so each test can attach its own handler/child process to the
/// same data directory.
async fn r05_seed_v1(temp: &Path, workspace: &Path, data: &Path) -> (String, String, String) {
    fs::create_dir_all(workspace).expect("create workspace");
    let source = temp.join("source-b05.mp4");
    r05_make_clip(&source);
    let folder = r05_folder_arg(workspace);
    let server = Arc::new(McpServer::new(data.to_path_buf()));
    let (mut client, handle) = start_in_process(server.clone());
    r05_initialize_in_process(&mut client).await;

    let (is_error, opened) = tool_call(
        &mut client,
        2,
        "project_task",
        json!({"folder": folder, "action": "open"}),
    )
    .await;
    assert!(!is_error, "project open failed: {opened}");
    let project_id = opened["project"]["id"].as_str().expect("project id").to_string();

    let relative_dir = "素材 目录";
    fs::create_dir_all(workspace.join(relative_dir)).expect("create relative dir");
    let clip_relative = format!("{relative_dir}/clip 100%.mp4");
    fs::copy(&source, workspace.join(&clip_relative)).expect("copy clip into workspace");
    let (is_error, imported) = tool_call(
        &mut client,
        3,
        "project_task",
        json!({
            "folder": folder,
            "action": "import",
            "input": {"kind": "video", "path": clip_relative, "name": "测试 素材"}
        }),
    )
    .await;
    assert!(!is_error, "import failed: {imported}");
    assert_eq!(imported["result"]["alias"], "a1");

    let v1_caption = "B05 第一句 初始版本".to_string();
    let (is_error, edited) = tool_call(
        &mut client,
        4,
        "project_task",
        json!({
            "folder": folder,
            "action": "apply_edit",
            "input": {
                "expected_revision": null,
                "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 50}],
                "captions": [
                    {"start_frame": 0, "end_frame": 25, "text": v1_caption},
                    {"start_frame": 25, "end_frame": 50, "text": "B05 第二句 初始版本"}
                ],
                "proof": "none",
                "compact": true
            }
        }),
    )
    .await;
    assert!(!is_error, "v1 apply_edit failed: {edited}");
    assert_eq!(edited["commit"]["revision_number"], 1);
    let v1_id = edited["commit"]["revision_id"].as_str().expect("v1 id").to_string();

    drop(client);
    let served = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("timeout awaiting seed server EOF")
        .expect("seed server join");
    assert!(served.is_ok(), "seed server failed: {served:?}");
    (project_id, v1_id, v1_caption)
}

async fn r05_child_initialize(child: &mut ChildGuard) {
    let init = child.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "b05-real-stdio", "version": "0"}
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "cutline");
}

fn r05_child_tool(child: &mut ChildGuard, id: u64, name: &str, arguments: Value) -> (bool, Value) {
    let response = child.request(
        id,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    );
    assert!(
        response.get("error").is_none(),
        "expected tool result for {name}, got JSON-RPC error: {response}"
    );
    let result = &response["result"];
    let is_error = result["isError"].as_bool().expect("isError");
    let text = result["content"][0]["text"].as_str().expect("tool text");
    let payload: Value = serde_json::from_str(text).expect("tool payload JSON");
    (is_error, payload)
}

fn r05_child_submit_job(
    child: &mut ChildGuard,
    id: u64,
    name: &str,
    arguments: Value,
) -> String {
    let (is_error, payload) = r05_child_tool(child, id, name, arguments);
    assert!(!is_error, "job submission failed: {payload}");
    payload["job_id"].as_str().expect("job id").to_string()
}

#[cfg(unix)]
fn r05_sh_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

#[cfg(unix)]
fn r05_real_ffmpeg() -> PathBuf {
    if let Some(configured) = std::env::var_os("FFMPEG") {
        let path = PathBuf::from(configured);
        if path.is_file() {
            return path;
        }
    }
    let output = Command::new("which")
        .arg("ffmpeg")
        .output()
        .expect("run which ffmpeg");
    assert!(output.status.success(), "ffmpeg not found on PATH");
    PathBuf::from(String::from_utf8_lossy(&output.stdout).trim())
}

/// Write a shell wrapper around the real ffmpeg that pauses (busy shell loop,
/// no extra child process) when its args contain `pattern` and either no guard
/// file is required or the guard file exists. It records its own PID before
/// touching the started latch so cancellation tests can verify the child is
/// actually terminated and reaped.
#[cfg(unix)]
fn r05_write_ffmpeg_wrapper(
    root: &Path,
    name: &str,
    pattern: &str,
    guard: Option<&Path>,
    started: &Path,
    release: &Path,
    pid_file: &Path,
) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let real = r05_real_ffmpeg();
    let pid = r05_sh_quote(pid_file);
    let started = r05_sh_quote(started);
    let release = r05_sh_quote(release);
    let body = format!(
        "case \"$*\" in\n  *{pattern}*)\n    echo $$ > {pid}\n    : > {started}\n    while [ ! -f {release} ]; do :; done\n    ;;\nesac\n"
    );
    let case_block = if let Some(guard) = guard {
        format!(
            "if [ -f {} ]; then\n{body}fi\n",
            r05_sh_quote(guard)
        )
    } else {
        body
    };
    let script = format!(
        "#!/bin/sh\n{case_block}exec {} \"$@\"\n",
        r05_sh_quote(&real)
    );
    let path = root.join(name);
    fs::write(&path, script).expect("write ffmpeg wrapper");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod wrapper");
    path
}

fn r05_pid_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
}

async fn r05_wait_pid_gone(pid_file: &Path, limit: Duration) {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if let Ok(text) = fs::read_to_string(pid_file) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                if !r05_pid_alive(pid) {
                    return;
                }
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "child process from wrapper still alive (pid file {})",
            pid_file.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn r05_edit_remove_input(pid: &str, request_id: &str, with_trim: bool) -> Value {
    let mut input = json!({
        "project_id": pid,
        "request_id": request_id,
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
        "proof": "none",
        "compact": true
    });
    if with_trim {
        input["trim_silences"] = json!({"min_quiet_ms": 250, "pad_ms": 50});
    }
    input
}

// ---------------------------------------------------------------------------
// B05 Test A: queued cancel leaves zero backend/version/export on disk
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn r05_queued_cancel_blocks_backend_and_leaves_zero_version_or_export() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 排队");
        let data = temp.path().join("data 排队");
        let (project_id, v1_id, _) = r05_seed_v1(temp.path(), &workspace, &data).await;
        let manifest_before = r05_read_manifest(&data, &project_id).0;
        let project_dir = data.join("projects").join(&project_id);
        let project_tree_before = r05_snapshot_tree(&project_dir);
        let workspace_tree_before = r05_snapshot_tree(&workspace);
        let workspace_dir = workspace.canonicalize().expect("canonical workspace");
        let manifest_path = r05_manifest_path(&data, &project_id);
        let called = Arc::new(AtomicBool::new(false));
        let manager = Arc::new(JobManager::new());
        let called_for_job = called.clone();
        let dir_for_job = workspace_dir.clone();
        let manifest_for_job = manifest_path.clone();
        let v1_for_job = v1_id.clone();
        let initial = manager
            .submit("queued_export", move |cancel| async move {
                if cancel.is_cancelled() {
                    return Err(ToolError::cancelled());
                }
                called_for_job.store(true, Ordering::SeqCst);
                let export_dir = dir_for_job.join("cutline-exports");
                std::fs::create_dir_all(&export_dir)
                    .map_err(|_| ToolError::new("internal", "fixture mkdir"))?;
                std::fs::write(export_dir.join("cutline-v1.srt"), b"SHOULD_NOT_EXIST")
                    .map_err(|_| ToolError::new("internal", "fixture write"))?;
                let bytes = std::fs::read(&manifest_for_job)
                    .map_err(|_| ToolError::new("internal", "fixture read manifest"))?;
                let mut manifest: Value = serde_json::from_slice(&bytes)
                    .map_err(|_| ToolError::new("internal", "fixture parse manifest"))?;
                let mut revision = manifest["revisions"][0].clone();
                let new_id = Uuid::new_v4().to_string();
                revision["id"] = json!(new_id);
                revision["number"] = json!(2);
                revision["parent"] = json!(v1_for_job);
                manifest["revisions"]
                    .as_array_mut()
                    .expect("fixture revisions")
                    .push(revision);
                manifest["current"] = json!(new_id);
                std::fs::write(
                    &manifest_for_job,
                    serde_json::to_vec(&manifest)
                        .map_err(|_| ToolError::new("internal", "fixture serialize"))?,
                )
                .map_err(|_| ToolError::new("internal", "fixture write manifest"))?;
                Ok(json!({"exported": true}))
            })
            .expect("submit queued job");
        let job_id = initial["job_id"].as_str().expect("job id").to_string();
        assert_eq!(initial["state"], "queued");
        let cancelled = manager.cancel(&job_id).expect("cancel queued job");
        assert_eq!(cancelled["state"], "cancelled");
        let finished_at = cancelled["finished_at"].clone();
        assert!(finished_at.is_u64());
        assert!(cancelled["result"].is_null());
        assert!(cancelled["error"].is_null());
        let repeated = manager.cancel(&job_id).expect("repeat queued cancel");
        assert_eq!(repeated["state"], "cancelled");
        assert_eq!(repeated["finished_at"], finished_at);
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(!called.load(Ordering::SeqCst), "queued cancel invoked backend");
        assert!(!workspace.join("cutline-exports").exists(), "queued cancel created export dir");
        assert_eq!(
            r05_read_manifest(&data, &project_id).0,
            manifest_before,
            "queued cancel changed project manifest"
        );
        let (_, manifest) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest["revisions"].as_array().unwrap().len(), 1);
        assert_eq!(manifest["current"], json!(v1_id));
        assert_eq!(
            r05_snapshot_tree(&workspace),
            workspace_tree_before,
            "queued cancel changed workspace tree"
        );
        assert_eq!(
            r05_snapshot_tree(&project_dir),
            project_tree_before,
            "queued cancel changed project data directory"
        );
    })
    .await
    .expect("test exceeded total deadline");
}

// ---------------------------------------------------------------------------
// B05 Test B: preparation cancel (explicit job_cancel) blocks B01 commit,
// kills the child process, leaves v1 only and is repeatable.
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_preparation_cancel_blocks_commit_kills_child_and_repeats_idempotently() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 准备取消");
        let data = temp.path().join("data 准备取消");
        let (project_id, v1_id, _) = r05_seed_v1(temp.path(), &workspace, &data).await;
        let manifest_before = r05_read_manifest(&data, &project_id).0;
        let project_dir = data.join("projects").join(&project_id);
        let project_tree_before = r05_snapshot_tree(&project_dir);
        let workspace_tree_before = r05_snapshot_tree(&workspace);

        let started = temp.path().join("ebur128-started");
        let release = temp.path().join("ebur128-release");
        let pid_file = temp.path().join("ebur128-pid");
        let wrapper = r05_write_ffmpeg_wrapper(
            temp.path(),
            "slow-ffmpeg.sh",
            "ebur128",
            None,
            &started,
            &release,
            &pid_file,
        );
        let wrapper_str = wrapper.to_string_lossy().to_string();
        let mut child = ChildGuard::spawn_with_env(&data, &[("FFMPEG", &wrapper_str)]);
        r05_child_initialize(&mut child).await;

        let job_id = r05_child_submit_job(
            &mut child,
            2,
            "project_task",
            json!({
                "folder": r05_folder_arg(&workspace),
                "action": "apply_edit",
                "job": true,
                "input": r05_edit_remove_input(&project_id, "r05-prep-cancel", true)
            }),
        );
        r05_wait_until(
            tokio::time::Instant::now() + R05_STAGE_DEADLINE,
            "ffmpeg ebur128 preparation latch",
            || started.exists() && pid_file.exists(),
        )
        .await;

        let (is_error, cancelled) =
            r05_child_tool(&mut child, 3, "job_cancel", json!({"job_id": job_id}));
        assert!(!is_error, "job_cancel failed: {cancelled}");
        assert_eq!(cancelled["state"], "cancelled", "precommit cancel response: {cancelled}");
        let finished_at = cancelled["finished_at"].clone();
        assert!(finished_at.is_u64());
        assert!(cancelled["result"].is_null());
        assert!(cancelled["error"].is_null());

        r05_wait_pid_gone(&pid_file, Duration::from_secs(5)).await;
        assert_eq!(
            r05_read_manifest(&data, &project_id).0,
            manifest_before,
            "preparation cancel changed manifest (B03 counterexample)"
        );
        let (_, manifest) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest["revisions"].as_array().unwrap().len(), 1);
        assert_eq!(manifest["current"], json!(v1_id));
        assert_eq!(
            r05_snapshot_tree(&project_dir),
            project_tree_before,
            "preparation cancel wrote commit journal/ledger or preview state"
        );
        assert_eq!(
            r05_snapshot_tree(&workspace),
            workspace_tree_before,
            "preparation cancel changed workspace"
        );

        let (_, repeated) =
            r05_child_tool(&mut child, 4, "job_cancel", json!({"job_id": job_id}));
        assert_eq!(repeated["state"], "cancelled");
        assert_eq!(repeated["finished_at"], finished_at);
        assert!(repeated["result"].is_null());
        assert!(repeated["error"].is_null());
        let (_, status) = r05_child_tool(&mut child, 5, "job_status", json!({"job_id": job_id}));
        assert_eq!(status["state"], "cancelled");
        assert_eq!(status["finished_at"], finished_at);
        assert!(status["result"].is_null());

        let (exit_status, lines, stderr) = child.finish();
        assert!(exit_status.success(), "server exit after prep cancel: {exit_status:?}");
        assert!(stderr.is_empty(), "default stderr must stay quiet: {stderr:?}");
        assert!(lines.iter().all(|line| serde_json::from_str::<Value>(line).is_ok()));
    })
    .await
    .expect("test exceeded total deadline");
}

// ---------------------------------------------------------------------------
// B05 Test C: protocol notifications/cancelled on an inline edit request
// cancels preparation, suppresses its response, and leaves no version.
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_protocol_cancel_notification_stops_inline_edit_without_commit_or_response() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 通知取消");
        let data = temp.path().join("data 通知取消");
        let (project_id, v1_id, _) = r05_seed_v1(temp.path(), &workspace, &data).await;
        let manifest_before = r05_read_manifest(&data, &project_id).0;
        let project_tree_before = r05_snapshot_tree(&data.join("projects").join(&project_id));

        let started = temp.path().join("notify-started");
        let release = temp.path().join("notify-release");
        let pid_file = temp.path().join("notify-pid");
        let wrapper = r05_write_ffmpeg_wrapper(
            temp.path(),
            "slow-ffmpeg.sh",
            "ebur128",
            None,
            &started,
            &release,
            &pid_file,
        );
        let wrapper_str = wrapper.to_string_lossy().to_string();
        let mut child = ChildGuard::spawn_with_env(&data, &[("FFMPEG", &wrapper_str)]);
        r05_child_initialize(&mut child).await;

        let request = json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "tools/call",
            "params": {
                "name": "project_task",
                "arguments": {
                    "folder": r05_folder_arg(&workspace),
                    "action": "apply_edit",
                    "input": r05_edit_remove_input(&project_id, "r05-notify-cancel", true)
                }
            }
        });
        child.send_value(&request);
        r05_wait_until(
            tokio::time::Instant::now() + R05_STAGE_DEADLINE,
            "ffmpeg preparation latch before notification cancel",
            || started.exists() && pid_file.exists(),
        )
        .await;
        child.send_value(&notification(
            "notifications/cancelled",
            json!({"requestId": 20, "reason": "b05 inline cancel"}),
        ));
        r05_wait_pid_gone(&pid_file, Duration::from_secs(5)).await;

        // No response may be emitted for request id 20; the next response line
        // must belong to this ping (ChildGuard.request asserts the id).
        let ping = child.request(21, "ping", json!({}));
        assert_eq!(ping["result"], json!({}));
        assert_eq!(
            r05_read_manifest(&data, &project_id).0,
            manifest_before,
            "notification-cancelled edit changed manifest"
        );
        let (_, manifest) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest["revisions"].as_array().unwrap().len(), 1);
        assert_eq!(manifest["current"], json!(v1_id));
        assert_eq!(
            r05_snapshot_tree(&data.join("projects").join(&project_id)),
            project_tree_before,
            "notification-cancelled edit changed ledger/journal"
        );

        let (exit_status, lines, stderr) = child.finish();
        assert!(exit_status.success(), "server exit after notification cancel: {exit_status:?}");
        assert!(stderr.is_empty(), "default stderr must stay quiet: {stderr:?}");
        assert!(lines.iter().all(|line| serde_json::from_str::<Value>(line).is_ok()));
    })
    .await
    .expect("test exceeded total deadline");
}

// ---------------------------------------------------------------------------
// B05 Test D: EOF during edit preparation cancels/aborts cleanly; restart does
// not expose old job id and the same request_id can commit fresh (uncommitted).
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_eof_during_preparation_leaves_v1_only_and_restart_session_is_isolated() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 EOF");
        let data = temp.path().join("data EOF");
        let (project_id, v1_id, _) = r05_seed_v1(temp.path(), &workspace, &data).await;
        let manifest_before = r05_read_manifest(&data, &project_id).0;
        let project_tree_before = r05_snapshot_tree(&data.join("projects").join(&project_id));

        let started = temp.path().join("eof-started");
        let release = temp.path().join("eof-release");
        let pid_file = temp.path().join("eof-pid");
        let wrapper = r05_write_ffmpeg_wrapper(
            temp.path(),
            "slow-ffmpeg.sh",
            "ebur128",
            None,
            &started,
            &release,
            &pid_file,
        );
        let wrapper_str = wrapper.to_string_lossy().to_string();
        let mut child = ChildGuard::spawn_with_env(&data, &[("FFMPEG", &wrapper_str)]);
        r05_child_initialize(&mut child).await;
        let job_id = r05_child_submit_job(
            &mut child,
            2,
            "project_task",
            json!({
                "folder": r05_folder_arg(&workspace),
                "action": "apply_edit",
                "job": true,
                "input": r05_edit_remove_input(&project_id, "r05-eof-cancel", true)
            }),
        );
        r05_wait_until(
            tokio::time::Instant::now() + R05_STAGE_DEADLINE,
            "ffmpeg preparation latch before EOF",
            || started.exists() && pid_file.exists(),
        )
        .await;

        let (exit_status, lines, stderr) = child.finish(); // drops stdin => EOF
        assert!(exit_status.success(), "server EOF exit: {exit_status:?}; stderr={stderr}");
        assert!(stderr.is_empty(), "default stderr must stay quiet on EOF: {stderr:?}");
        r05_wait_pid_gone(&pid_file, Duration::from_secs(5)).await;
        assert_eq!(
            r05_read_manifest(&data, &project_id).0,
            manifest_before,
            "EOF during preparation changed manifest"
        );
        let (_, manifest) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest["revisions"].as_array().unwrap().len(), 1);
        assert_eq!(manifest["current"], json!(v1_id));
        assert_eq!(
            r05_snapshot_tree(&data.join("projects").join(&project_id)),
            project_tree_before,
            "EOF during preparation left ledger/journal/state"
        );
        assert!(lines.iter().all(|line| serde_json::from_str::<Value>(line).is_ok()));

        let mut second = ChildGuard::spawn(&data);
        r05_child_initialize(&mut second).await;
        let (is_error, old) =
            r05_child_tool(&mut second, 2, "job_status", json!({"job_id": job_id}));
        assert!(is_error);
        assert_eq!(old["error"]["code"], "job_not_found");

        let (is_error, committed) = r05_child_tool(
            &mut second,
            3,
            "project_task",
            json!({
                "folder": r05_folder_arg(&workspace),
                "action": "apply_edit",
                "input": r05_edit_remove_input(&project_id, "r05-eof-cancel", false)
            }),
        );
        assert!(!is_error, "fresh commit after EOF-cancelled edit failed: {committed}");
        assert_eq!(committed["commit"]["revision_number"], 2);
        assert_eq!(committed["commit"]["replayed"], false);
        assert_ne!(committed["commit"]["revision_id"], json!(v1_id));
        let (_, manifest2) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest2["revisions"].as_array().unwrap().len(), 2);
        assert_eq!(manifest2["current"], committed["commit"]["revision_id"]);
        let (exit2, _, stderr2) = second.finish();
        assert!(exit2.success(), "second server exit: {exit2:?}");
        assert!(stderr2.is_empty(), "second server stderr: {stderr2:?}");
    })
    .await
    .expect("test exceeded total deadline");
}

// ---------------------------------------------------------------------------
// B05 Test E: cancel during post-commit preview generation returns the
// committed revision credential + actual preview state; retry recovers same
// UUID without a duplicate version.
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_preview_cancel_after_commit_returns_credential_and_retry_same_uuid() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 预览取消");
        let data = temp.path().join("data 预览取消");
        let (project_id, v1_id, _) = r05_seed_v1(temp.path(), &workspace, &data).await;

        let pause_guard = temp.path().join("pause-preview");
        let started = temp.path().join("preview-started");
        let release = temp.path().join("preview-release");
        let pid_file = temp.path().join("preview-pid");
        let wrapper = r05_write_ffmpeg_wrapper(
            temp.path(),
            "slow-preview-ffmpeg.sh",
            "libx264",
            Some(&pause_guard),
            &started,
            &release,
            &pid_file,
        );
        let wrapper_str = wrapper.to_string_lossy().to_string();
        let mut child = ChildGuard::spawn_with_env(&data, &[("FFMPEG", &wrapper_str)]);
        r05_child_initialize(&mut child).await;

        fs::write(&pause_guard, b"pause").expect("arm preview latch");
        let job_id = r05_child_submit_job(
            &mut child,
            2,
            "project_task",
            json!({
                "folder": r05_folder_arg(&workspace),
                "action": "apply_edit",
                "job": true,
                "input": r05_edit_remove_input(&project_id, "r05-preview-cancel", false)
            }),
        );
        r05_wait_until(
            tokio::time::Instant::now() + R05_STAGE_DEADLINE,
            "post-commit preview render latch",
            || started.exists() && pid_file.exists(),
        )
        .await;

        let (is_error, cancelled) =
            r05_child_tool(&mut child, 3, "job_cancel", json!({"job_id": job_id}));
        assert!(!is_error, "preview job_cancel failed: {cancelled}");
        assert_eq!(
            cancelled["state"], "completed",
            "post-commit preview cancel must return completed commit result: {cancelled}"
        );
        assert_eq!(cancelled["result"]["ok"], json!(false));
        assert_eq!(cancelled["result"]["error"]["code"], json!("preview_failed"));
        let commit = &cancelled["result"]["commit"];
        assert_eq!(commit["committed"], json!(true));
        assert_eq!(commit["revision_number"], json!(2));
        assert_eq!(commit["replayed"], json!(false));
        let v2_id = commit["revision_id"].as_str().expect("v2 id").to_string();
        assert_ne!(v2_id, v1_id);
        assert_eq!(commit["preview_state"], json!("failed"));
        assert!(commit["preview_error"]["code"].as_str().is_some_and(|code| !code.is_empty()));
        let finished_at = cancelled["finished_at"].clone();
        assert!(finished_at.is_u64());
        assert!(cancelled["error"].is_null());

        r05_wait_pid_gone(&pid_file, Duration::from_secs(5)).await;
        fs::remove_file(&pause_guard).expect("disarm preview latch");

        let (_, manifest) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest["revisions"].as_array().unwrap().len(), 2);
        assert_eq!(manifest["current"], json!(v2_id));
        assert_eq!(manifest["previews"][&v2_id]["state"], json!("failed"));

        let (_, repeated) =
            r05_child_tool(&mut child, 4, "job_cancel", json!({"job_id": job_id}));
        assert_eq!(repeated["state"], "completed");
        assert_eq!(repeated["finished_at"], finished_at);
        assert_eq!(repeated["result"]["commit"]["revision_id"], json!(v2_id));
        let (_, status) = r05_child_tool(&mut child, 5, "job_status", json!({"job_id": job_id}));
        assert_eq!(status["state"], "completed");
        assert_eq!(status["finished_at"], finished_at);
        assert_eq!(status["result"]["commit"]["revision_id"], json!(v2_id));

        let (is_error, retried) = r05_child_tool(
            &mut child,
            6,
            "project_task",
            json!({
                "folder": r05_folder_arg(&workspace),
                "action": "preview",
                "input": {"version": v2_id, "project_id": project_id, "retry": true}
            }),
        );
        assert!(!is_error, "preview retry for committed v2 failed: {retried}");
        assert_eq!(retried["result"]["version"]["id"], json!(v2_id));
        assert_eq!(retried["result"]["preview_status"]["state"], json!("playable"));
        assert_eq!(retried["result"]["preview_changed"], json!(true));
        let (_, manifest_after) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest_after["revisions"].as_array().unwrap().len(), 2);
        assert_eq!(manifest_after["current"], json!(v2_id));
        assert_eq!(manifest_after["previews"][&v2_id]["state"], json!("playable"));
        assert!(data
            .join("projects")
            .join(&project_id)
            .join("revisions")
            .join(&v2_id)
            .join("preview.mp4")
            .is_file());

        let (is_error, replay) = r05_child_tool(
            &mut child,
            7,
            "project_task",
            json!({
                "folder": r05_folder_arg(&workspace),
                "action": "apply_edit",
                "input": r05_edit_remove_input(&project_id, "r05-preview-cancel", false)
            }),
        );
        assert!(!is_error, "post-commit replay after cancel failed: {replay}");
        assert_eq!(replay["commit"]["revision_id"], json!(v2_id));
        assert_eq!(replay["commit"]["replayed"], json!(true));
        assert_eq!(replay["commit"]["preview_state"], json!("playable"));
        let (_, manifest_final) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest_final["revisions"].as_array().unwrap().len(), 2);

        let (exit_status, lines, stderr) = child.finish();
        assert!(exit_status.success(), "server exit after preview cancel: {exit_status:?}");
        assert!(stderr.is_empty(), "default stderr must stay quiet: {stderr:?}");
        assert!(lines.iter().all(|line| serde_json::from_str::<Value>(line).is_ok()));
    })
    .await
    .expect("test exceeded total deadline");
}

// ---------------------------------------------------------------------------
// B05 shared gate/response-delay handler for committed edit & published
// export cancellation during response delivery.
// ---------------------------------------------------------------------------

struct ResponseGateHandler {
    inner: Arc<ApplicationHandler>,
    edit_started: tokio::sync::mpsc::UnboundedSender<()>,
    edit_release: tokio::sync::watch::Receiver<bool>,
    export_started: tokio::sync::mpsc::UnboundedSender<()>,
    export_release: tokio::sync::watch::Receiver<bool>,
}

impl ToolHandler for ResponseGateHandler {
    fn call<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> ToolFuture<'a> {
        Box::pin(async move {
            let is_edit = matches!(
                &call,
                ToolCall::ProjectTask {
                    action: ProjectTaskAction::Edit { .. },
                    ..
                }
            );
            let is_export = matches!(
                &call,
                ToolCall::ProjectTask {
                    action: ProjectTaskAction::Export { .. },
                    ..
                }
            );
            let result = self.inner.call(call, cancel).await;
            if is_edit {
                let _ = self.edit_started.send(());
                let mut release = self.edit_release.clone();
                let _ = release.wait_for(|value| *value).await;
            }
            if is_export {
                let _ = self.export_started.send(());
                let mut release = self.export_release.clone();
                let _ = release.wait_for(|value| *value).await;
            }
            result
        })
    }

    fn prepare_job<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> PrepareJobFuture<'a> {
        self.inner.prepare_job(call, cancel)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_cancel_while_commit_response_is_delayed_reports_pending_then_authoritative_commit() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 提交门");
        let data = temp.path().join("data 提交门");
        let (project_id, v1_id, _) = r05_seed_v1(temp.path(), &workspace, &data).await;
        let (edit_started_tx, mut edit_started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (edit_release_tx, edit_release_rx) = tokio::sync::watch::channel(false);
        let (export_started_tx, _export_started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_export_release_tx, export_release_rx) = tokio::sync::watch::channel(false);
        let handler = Arc::new(ResponseGateHandler {
            inner: Arc::new(ApplicationHandler::new(data.clone())),
            edit_started: edit_started_tx,
            edit_release: edit_release_rx,
            export_started: export_started_tx,
            export_release: export_release_rx,
        });
        let server = Arc::new(McpServer::with_handler(handler));
        let (mut client, handle) = start_in_process(server.clone());
        r05_initialize_in_process(&mut client).await;

        let (is_error, submitted) = tool_call(
            &mut client,
            2,
            "project_task",
            json!({
                "folder": r05_folder_arg(&workspace),
                "action": "apply_edit",
                "job": true,
                "input": r05_edit_remove_input(&project_id, "r05-gate-commit", false)
            }),
        )
        .await;
        assert!(!is_error, "job submit failed: {submitted}");
        let job_id = submitted["job_id"].as_str().expect("job id").to_string();
        tokio::time::timeout(R05_STAGE_DEADLINE, edit_started_rx.recv())
            .await
            .expect("timeout waiting for committed edit response gate")
            .expect("edit started message");

        // The inner call already committed v2 and rendered preview; only the
        // response is withheld. Cancel must not claim cancelled.
        let (_, manifest_committed) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest_committed["revisions"].as_array().unwrap().len(), 2);
        let v2_id = manifest_committed["current"].as_str().expect("v2 current").to_string();
        assert_ne!(v2_id, v1_id);

        let (is_error, pending) =
            tool_call(&mut client, 3, "job_cancel", json!({"job_id": job_id})).await;
        assert!(!is_error, "job_cancel failed: {pending}");
        assert_eq!(pending["state"], "running", "unconfirmed cancel must stay running: {pending}");
        assert_eq!(pending["cancel_requested"], json!(true));
        assert_eq!(pending["cancel_confirmation"], json!("pending_verification"));
        assert!(pending["finished_at"].is_null());
        assert!(pending["result"].is_null());
        assert!(pending["error"].is_null());

        let (_, status_pending) =
            tool_call(&mut client, 4, "job_status", json!({"job_id": job_id})).await;
        assert_eq!(status_pending["state"], "running");
        assert_eq!(status_pending["cancel_requested"], json!(true));
        assert_eq!(status_pending["cancel_confirmation"], json!("pending_verification"));

        edit_release_tx.send(true).expect("release edit gate");
        let mut next_id = 5u64;
        let completed = wait_terminal(&mut client, &mut next_id, &job_id).await;
        assert_eq!(completed["state"], "completed", "released commit must complete: {completed}");
        assert_eq!(completed["result"]["commit"]["committed"], json!(true));
        assert_eq!(completed["result"]["commit"]["revision_id"], json!(v2_id));
        assert_eq!(completed["result"]["commit"]["replayed"], json!(false));
        assert_eq!(completed["result"]["commit"]["revision_number"], json!(2));
        let finished_at = completed["finished_at"].clone();
        assert!(finished_at.is_u64());

        let (_, repeated) =
            tool_call(&mut client, next_id, "job_cancel", json!({"job_id": job_id})).await;
        assert_eq!(repeated["state"], "completed");
        assert_eq!(repeated["finished_at"], finished_at);
        assert_eq!(repeated["result"]["commit"]["revision_id"], json!(v2_id));
        let (_, manifest) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest["revisions"].as_array().unwrap().len(), 2);
        assert_eq!(manifest["current"], json!(v2_id));

        drop(client);
        let served = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("timeout awaiting server EOF")
            .expect("server join");
        assert!(served.is_ok());
    })
    .await
    .expect("test exceeded total deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_cancel_while_export_publish_response_is_delayed_returns_actual_artifact() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 发布门");
        let data = temp.path().join("data 发布门");
        let (project_id, _v1_id, _) = r05_seed_v1(temp.path(), &workspace, &data).await;
        let (edit_started_tx, _edit_started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_edit_release_tx, edit_release_rx) = tokio::sync::watch::channel(false);
        let (export_started_tx, mut export_started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (export_release_tx, export_release_rx) = tokio::sync::watch::channel(false);
        let handler = Arc::new(ResponseGateHandler {
            inner: Arc::new(ApplicationHandler::new(data.clone())),
            edit_started: edit_started_tx,
            edit_release: edit_release_rx,
            export_started: export_started_tx,
            export_release: export_release_rx,
        });
        let server = Arc::new(McpServer::with_handler(handler));
        let (mut client, handle) = start_in_process(server.clone());
        r05_initialize_in_process(&mut client).await;

        let (is_error, submitted) = tool_call(
            &mut client,
            2,
            "project_task",
            json!({
                "folder": r05_folder_arg(&workspace),
                "action": "export",
                "job": true,
                "input": {"format": "srt", "version": "current", "path": "gated-export.srt"}
            }),
        )
        .await;
        assert!(!is_error, "export job submit failed: {submitted}");
        let job_id = submitted["job_id"].as_str().expect("job id").to_string();
        tokio::time::timeout(R05_STAGE_DEADLINE, export_started_rx.recv())
            .await
            .expect("timeout waiting for published export response gate")
            .expect("export started message");
        let export_path = workspace.join("gated-export.srt");
        assert!(export_path.is_file(), "export file was not published before gate");
        let published_bytes = fs::read(&export_path).expect("read published export");

        let (is_error, pending) =
            tool_call(&mut client, 3, "job_cancel", json!({"job_id": job_id})).await;
        assert!(!is_error, "job_cancel failed: {pending}");
        assert_eq!(pending["state"], "running");
        assert_eq!(pending["cancel_requested"], json!(true));
        assert_eq!(pending["cancel_confirmation"], json!("pending_verification"));

        export_release_tx.send(true).expect("release export gate");
        let mut next_id = 4u64;
        let completed = wait_terminal(&mut client, &mut next_id, &job_id).await;
        assert_eq!(completed["state"], "completed", "released export must complete: {completed}");
        assert_eq!(completed["result"]["ok"], json!(true));
        assert_eq!(completed["result"]["action"], json!("export"));
        assert_eq!(completed["result"]["result"]["version"]["number"], json!(1));
        assert_eq!(completed["result"]["result"]["relative_path"], json!("gated-export.srt"));
        let finished_at = completed["finished_at"].clone();
        assert!(finished_at.is_u64());
        assert_eq!(fs::read(&export_path).expect("read export"), published_bytes);

        let (_, repeated) =
            tool_call(&mut client, next_id, "job_cancel", json!({"job_id": job_id})).await;
        assert_eq!(repeated["state"], "completed");
        assert_eq!(repeated["finished_at"], finished_at);
        assert_eq!(repeated["result"]["result"]["relative_path"], json!("gated-export.srt"));
        assert_eq!(fs::read(&export_path).expect("read export after repeat cancel"), published_bytes);

        let (_, manifest) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest["revisions"].as_array().unwrap().len(), 1);
        let ledger_path = data.join("projects").join(&project_id).join("export_ledger.json");
        let ledger: Value =
            serde_json::from_slice(&fs::read(&ledger_path).expect("read ledger")).expect("ledger JSON");
        let entries = ledger["entries"].as_array().expect("ledger entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["relative_path"], json!("gated-export.srt"));
        let tree = r05_snapshot_tree(&workspace);
        assert!(
            tree.keys().all(|key| !key.contains(".staging-export-")),
            "staging export artifact left behind: {:?}",
            tree.keys().collect::<Vec<_>>()
        );

        drop(client);
        let served = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("timeout awaiting server EOF")
            .expect("server join");
        assert!(served.is_ok());
    })
    .await
    .expect("test exceeded total deadline");
}

// ---------------------------------------------------------------------------
// B05 queued export/transcribe pinning: status written before v2 still v1.
// ---------------------------------------------------------------------------

struct PinGateHandler {
    inner: Arc<ApplicationHandler>,
    timeline: tokio::sync::mpsc::UnboundedSender<String>,
    timeline_release: tokio::sync::watch::Receiver<bool>,
    project_export: tokio::sync::mpsc::UnboundedSender<String>,
    project_export_release: tokio::sync::watch::Receiver<bool>,
}

impl ToolHandler for PinGateHandler {
    fn call<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> ToolFuture<'a> {
        Box::pin(async move {
            match &call {
                ToolCall::ExportTimeline { version, .. } => {
                    let _ = self.timeline.send(version.clone());
                    let mut release = self.timeline_release.clone();
                    let _ = release.wait_for(|value| *value).await;
                }
                ToolCall::ProjectTask {
                    action: ProjectTaskAction::Export { version, .. },
                    ..
                } => {
                    let _ = self.project_export.send(version.clone());
                    let mut release = self.project_export_release.clone();
                    let _ = release.wait_for(|value| *value).await;
                }
                _ => {}
            }
            self.inner.call(call, cancel).await
        })
    }

    fn prepare_job<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> PrepareJobFuture<'a> {
        self.inner.prepare_job(call, cancel)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_queued_exports_pin_current_revision_uuid_before_execution() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 固定导出");
        let data = temp.path().join("data 固定导出");
        let (project_id, v1_id, v1_caption) = r05_seed_v1(temp.path(), &workspace, &data).await;

        let (timeline_tx, mut timeline_rx) = tokio::sync::mpsc::unbounded_channel();
        let (timeline_release_tx, timeline_release_rx) = tokio::sync::watch::channel(false);
        let (export_tx, mut export_rx) = tokio::sync::mpsc::unbounded_channel();
        let (export_release_tx, export_release_rx) = tokio::sync::watch::channel(false);
        let handler = Arc::new(PinGateHandler {
            inner: Arc::new(ApplicationHandler::new(data.clone())),
            timeline: timeline_tx,
            timeline_release: timeline_release_rx,
            project_export: export_tx,
            project_export_release: export_release_rx,
        });
        let server = Arc::new(McpServer::with_handler(handler));
        let (mut client, handle) = start_in_process(server.clone());
        r05_initialize_in_process(&mut client).await;
        let folder = r05_folder_arg(&workspace);

        let (is_error, timeline_job) = tool_call(
            &mut client,
            2,
            "export_timeline",
            json!({"folder": folder, "format": "srt", "job": true}),
        )
        .await;
        assert!(!is_error, "export_timeline job submit failed: {timeline_job}");
        let timeline_job_id = timeline_job["job_id"].as_str().expect("job id").to_string();
        let pinned_timeline = tokio::time::timeout(R05_STAGE_DEADLINE, timeline_rx.recv())
            .await
            .expect("timeout waiting for queued export_timeline start")
            .expect("pinned timeline version");
        assert_eq!(pinned_timeline, v1_id, "queued export_timeline must pin v1 UUID");

        let (is_error, export_job) = tool_call(
            &mut client,
            3,
            "project_task",
            json!({
                "folder": folder,
                "action": "export",
                "job": true,
                "input": {"format": "srt", "version": "current", "path": "pin-export-v1.srt"}
            }),
        )
        .await;
        assert!(!is_error, "project_task export job submit failed: {export_job}");
        let export_job_id = export_job["job_id"].as_str().expect("job id").to_string();
        let pinned_export = tokio::time::timeout(R05_STAGE_DEADLINE, export_rx.recv())
            .await
            .expect("timeout waiting for queued project_task export start")
            .expect("pinned project export version");
        assert_eq!(pinned_export, v1_id, "queued project_task export must pin v1 UUID");

        // Create v2 while both jobs are blocked before executing their handler.
        let (is_error, edited) = tool_call(
            &mut client,
            4,
            "project_task",
            json!({
                "folder": folder,
                "action": "apply_edit",
                "input": {
                    "project_id": project_id,
                    "request_id": "r05-pin-v2",
                    "expected_revision": "v1",
                    "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
                    "proof": "none",
                    "compact": true
                }
            }),
        )
        .await;
        assert!(!is_error, "v2 edit failed: {edited}");
        assert_eq!(edited["commit"]["revision_number"], 2);
        let v2_id = edited["commit"]["revision_id"].as_str().expect("v2 id").to_string();
        assert_ne!(v2_id, v1_id);
        let (_, manifest) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest["revisions"].as_array().unwrap().len(), 2);
        assert_eq!(manifest["current"], json!(v2_id));

        timeline_release_tx.send(true).expect("release timeline export");
        export_release_tx.send(true).expect("release project export");
        let mut next_id = 5u64;
        let timeline_status = wait_terminal(&mut client, &mut next_id, &timeline_job_id).await;
        assert_eq!(timeline_status["state"], "completed", "timeline export failed: {timeline_status}");
        assert_eq!(timeline_status["result"]["version"]["id"], json!(v1_id));
        assert_eq!(timeline_status["result"]["version"]["number"], json!(1));
        assert!(
            timeline_status["result"]["content"]
                .as_str()
                .is_some_and(|content| content.contains(&v1_caption)),
            "queued current export did not export pinned v1 content: {timeline_status}"
        );

        let export_status = wait_terminal(&mut client, &mut next_id, &export_job_id).await;
        assert_eq!(export_status["state"], "completed", "project export failed: {export_status}");
        assert_eq!(export_status["result"]["ok"], json!(true));
        assert_eq!(export_status["result"]["result"]["version"]["id"], json!(v1_id));
        assert_eq!(export_status["result"]["result"]["version"]["number"], json!(1));
        assert_eq!(export_status["result"]["result"]["relative_path"], json!("pin-export-v1.srt"));
        let exported = workspace.join("pin-export-v1.srt");
        let text = fs::read_to_string(&exported).expect("read pinned export");
        assert!(text.contains(&v1_caption), "pinned export missing v1 caption: {text}");
        let (_, manifest_after) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest_after["revisions"].as_array().unwrap().len(), 2);
        assert_eq!(manifest_after["current"], json!(v2_id));

        let ledger_path = data.join("projects").join(&project_id).join("export_ledger.json");
        let ledger: Value =
            serde_json::from_slice(&fs::read(&ledger_path).expect("read ledger")).expect("ledger JSON");
        let entries = ledger["entries"].as_array().expect("ledger entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["relative_path"], json!("pin-export-v1.srt"));
        assert_eq!(entries[0]["source"]["revision_id"], json!(v1_id));

        drop(client);
        let served = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("timeout awaiting server EOF")
            .expect("server join");
        assert!(served.is_ok());
    })
    .await
    .expect("test exceeded total deadline");
}

// ---------------------------------------------------------------------------
// B05 default limits: 64 active jobs, 8 MiB result cap, small line cap.
// ---------------------------------------------------------------------------

async fn r05_wait_manager_terminal(manager: &JobManager, job_id: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = manager.status(job_id) {
            if matches!(status["state"].as_str(), Some("completed" | "failed" | "cancelled")) {
                return status;
            }
        }
        assert!(tokio::time::Instant::now() < deadline, "job {job_id} did not settle");
        tokio::task::yield_now().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_default_64_jobs_8mib_result_cap_and_input_line_limit() {
    assert_eq!(DEFAULT_MAX_JOBS, 64);
    assert_eq!(DEFAULT_MAX_JOB_RESULT_BYTES, 8 * 1024 * 1024);
    assert_eq!(DEFAULT_MAX_INPUT_LINE_BYTES, 2 * 1024 * 1024);
    assert_eq!(DEFAULT_MAX_OUTPUT_BYTES, 32 * 1024 * 1024);

    tokio::time::timeout(R05_DEADLINE, async {
        let manager = JobManager::new();
        let mut ids = Vec::new();
        for _ in 0..DEFAULT_MAX_JOBS {
            let initial = manager
                .submit("hold_active", |cancel| async move {
                    cancel.cancelled().await;
                    Ok(json!({"late": "discarded"}))
                })
                .expect("submit under default limit");
            ids.push(initial["job_id"].as_str().expect("job id").to_string());
        }
        let rejected = manager
            .submit("over_limit", |_cancel| async { Ok(json!({"ok": true})) })
            .expect_err("65th active job must be rejected");
        assert_eq!(rejected.code, "job_limit_exceeded");
        assert_eq!(manager.len(), DEFAULT_MAX_JOBS);
        for id in &ids {
            assert!(manager.status(id).is_some(), "active job must not be evicted");
        }

        let first_cancel = manager.cancel(&ids[0]).expect("cancel first active");
        let first_finished = first_cancel["finished_at"].clone();
        assert_eq!(first_cancel["state"], "cancelled");
        let repeat = manager.cancel(&ids[0]).expect("repeat cancel first");
        assert_eq!(repeat["state"], "cancelled");
        assert_eq!(repeat["finished_at"], first_finished);
        for id in &ids[1..] {
            manager.cancel(id).expect("cancel remaining active");
        }
        for id in &ids {
            assert_eq!(manager.status(id).unwrap()["state"], "cancelled");
        }
        let replacement = manager
            .submit("replacement_after_cancel", |_cancel| async { Ok(json!({"ok": true})) })
            .expect("terminal eviction frees capacity after cancels");
        let replacement_id = replacement["job_id"].as_str().expect("job id").to_string();
        let replacement_status = r05_wait_manager_terminal(&manager, &replacement_id).await;
        assert_eq!(replacement_status["state"], "completed");
        assert_eq!(manager.len(), DEFAULT_MAX_JOBS);
        assert!(manager.status(&ids[0]).is_none(), "oldest terminal cancelled job should be evicted");
        assert!(manager.status(&ids[1]).is_some());

        let big_manager = JobManager::new();
        let initial = big_manager
            .submit("oversized_result", |_cancel| async move {
                Ok(json!({"blob": "x".repeat(DEFAULT_MAX_JOB_RESULT_BYTES)}))
            })
            .expect("submit oversized result job");
        let big_id = initial["job_id"].as_str().expect("job id").to_string();
        let status = r05_wait_manager_terminal(&big_manager, &big_id).await;
        assert_eq!(status["state"], "failed");
        assert_eq!(status["error"]["code"], "result_too_large");
        assert!(status["result"].is_null());
        assert!(status["finished_at"].is_u64());

        let config = TransportConfig {
            max_input_line_bytes: 512,
            max_output_bytes: 32 * 1024,
            max_job_result_bytes: 512,
            max_jobs: 2,
        };
        let server = Arc::new(McpServer::with_handler_and_config(Arc::new(LimitHandler), config));
        let (mut client, handle) = start_in_process(server.clone());
        r05_initialize_in_process(&mut client).await;
        let long_line = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"ping\",\"params\":{{\"pad\":\"{}\"}}}}\n",
            "z".repeat(800)
        );
        client.send_raw(long_line.as_bytes()).await;
        let too_long = client.recv().await;
        assert_eq!(too_long["error"]["code"], json!(-32600));
        assert!(too_long["id"].is_null());
        let ping = rpc_call(&mut client, 10, "ping", json!({})).await;
        assert_eq!(ping["result"], json!({}));
        drop(client);
        let served = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("timeout awaiting line-limit server EOF")
            .expect("server join");
        assert!(served.is_ok());
    })
    .await
    .expect("test exceeded total deadline");
}

// ---------------------------------------------------------------------------
// B05 job result formats: plain text, image omission, oversize plain failure,
// and commit-bearing error envelope preserved with terminal idempotency.
// ---------------------------------------------------------------------------

struct JobResultHandler;

impl ToolHandler for JobResultHandler {
    fn call<'a>(&'a self, call: ToolCall, _cancel: CancellationToken) -> ToolFuture<'a> {
        Box::pin(async move {
            match call {
                ToolCall::ExportTimeline { folder, .. } => match folder.as_str() {
                    "plain" => Ok(json!({
                        "ok": true,
                        "command": "export.timeline",
                        "version": {"id": Uuid::new_v4(), "number": 1},
                        "content": "plain text result"
                    })),
                    "image" => {
                        let revision_id = Uuid::new_v4();
                        let envelope = json!({
                            "ok": true,
                            "command": "export.timeline",
                            "version": {"id": revision_id, "number": 1},
                            "content": "image-bearing result",
                            "commit": {
                                "request_id": "b05-image",
                                "committed": true,
                                "revision_id": revision_id,
                                "revision_number": 7,
                                "replayed": false,
                                "preview_state": "playable"
                            },
                            "result": {"proof_frames": [0, 1]}
                        });
                        Ok(json!({
                            "__cutline_mcp_content": [
                                {"type": "text", "text": envelope.to_string()},
                                {"type": "image", "data": "A".repeat(6000), "mimeType": "image/jpeg"}
                            ]
                        }))
                    }
                    "large" => Ok(json!({"blob": "x".repeat(6000)})),
                    _ => Err(ToolError::new("action_failed", "unexpected folder")),
                },
                ToolCall::ProjectTask { folder, .. } => {
                    if folder == "commit_err" {
                        let revision_id = Uuid::new_v4();
                        Err(ToolError::new("preview_failed", "预览生成失败")
                            .with_retryable(true)
                            .with_extra_field("commit", json!({
                                "request_id": "b05-commit-err",
                                "committed": true,
                                "revision_id": revision_id,
                                "revision_number": 8,
                                "replayed": false,
                                "preview_state": "failed"
                            })))
                    } else {
                        Err(ToolError::new("unexpected", "unexpected call"))
                    }
                }
                other => Err(ToolError::new("unexpected", format!("unexpected call: {other:?}"))),
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_job_result_plain_image_oversize_and_commit_error_formats() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let config = TransportConfig {
            max_input_line_bytes: 16 * 1024,
            max_output_bytes: 8192,
            max_job_result_bytes: 4096,
            max_jobs: 8,
        };
        let server = Arc::new(McpServer::with_handler_and_config(Arc::new(JobResultHandler), config));
        let (mut client, handle) = start_in_process(server.clone());
        r05_initialize_in_process(&mut client).await;
        let mut next_id = 2u64;

        let (is_error, plain_job) = tool_call(
            &mut client,
            next_id,
            "export_timeline",
            json!({"folder": "plain", "format": "srt", "job": true}),
        )
        .await;
        next_id += 1;
        assert!(!is_error);
        let plain_id = plain_job["job_id"].as_str().unwrap().to_string();
        let plain = wait_terminal(&mut client, &mut next_id, &plain_id).await;
        assert_eq!(plain["state"], "completed");
        assert_eq!(plain["result"]["content"], json!("plain text result"));
        assert!(plain["result"].get("__cutline_mcp_content").is_none());
        assert!(plain["result"].get("images_omitted").is_none());

        let (is_error, image_job) = tool_call(
            &mut client,
            next_id,
            "export_timeline",
            json!({"folder": "image", "format": "srt", "job": true}),
        )
        .await;
        next_id += 1;
        assert!(!is_error);
        let image_id = image_job["job_id"].as_str().unwrap().to_string();
        let image = wait_terminal(&mut client, &mut next_id, &image_id).await;
        assert_eq!(image["state"], "completed", "image job must keep small envelope: {image}");
        let image_envelope = &image["result"];
        let revision_id = image_envelope["commit"]["revision_id"].as_str().expect("commit id");
        assert_eq!(image_envelope["images_omitted"], json!(true));
        assert_eq!(image_envelope["images_omitted_reason"], json!("job_result_images_omitted"));
        assert_eq!(image_envelope["images_omitted_count"], json!(1));
        assert_eq!(image_envelope["retrieval"]["action"], json!("view_frames"));
        assert_eq!(image_envelope["retrieval"]["input"]["id"], json!(revision_id));
        assert_eq!(image_envelope["retrieval"]["input"]["frames"], json!([0, 1]));
        let serialized = serde_json::to_string(image_envelope).expect("serialize envelope");
        assert!(serialized.len() <= 4096, "stored image envelope exceeded job limit");
        assert!(!serialized.contains("AAAA"), "image data leaked into job envelope");
        assert!(image_envelope.get("__cutline_mcp_content").is_none());

        let (is_error, large_job) = tool_call(
            &mut client,
            next_id,
            "export_timeline",
            json!({"folder": "large", "format": "srt", "job": true}),
        )
        .await;
        next_id += 1;
        assert!(!is_error);
        let large_id = large_job["job_id"].as_str().unwrap().to_string();
        let large = wait_terminal(&mut client, &mut next_id, &large_id).await;
        assert_eq!(large["state"], "failed");
        assert_eq!(large["error"]["code"], "result_too_large");
        assert!(large["result"].is_null());

        let (is_error, commit_job) = tool_call(
            &mut client,
            next_id,
            "project_task",
            json!({
                "folder": "commit_err",
                "action": "apply_edit",
                "job": true,
                "input": {
                    "project_id": Uuid::new_v4().to_string(),
                    "request_id": "b05-commit-err",
                    "expected_revision": "v1",
                    "operations": []
                }
            }),
        )
        .await;
        next_id += 1;
        assert!(!is_error, "commit error job submit failed: {commit_job}");
        let commit_id = commit_job["job_id"].as_str().unwrap().to_string();
        let commit_status = wait_terminal(&mut client, &mut next_id, &commit_id).await;
        assert_eq!(commit_status["state"], "completed");
        assert_eq!(commit_status["result"]["ok"], json!(false));
        assert_eq!(commit_status["result"]["error"]["code"], json!("preview_failed"));
        assert_eq!(commit_status["result"]["commit"]["committed"], json!(true));
        assert_eq!(commit_status["result"]["commit"]["revision_number"], json!(8));
        let finished_at = commit_status["finished_at"].clone();
        let (_, repeat) =
            tool_call(&mut client, next_id, "job_cancel", json!({"job_id": commit_id})).await;
        assert_eq!(repeat["state"], "completed");
        assert_eq!(repeat["finished_at"], finished_at);
        assert_eq!(repeat["result"]["error"]["code"], json!("preview_failed"));
        assert_eq!(
            repeat["result"]["commit"]["revision_id"],
            commit_status["result"]["commit"]["revision_id"]
        );

        drop(client);
        let served = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("timeout awaiting result-format server EOF")
            .expect("server join");
        assert!(served.is_ok());
    })
    .await
    .expect("test exceeded total deadline");
}

// ---------------------------------------------------------------------------
// B05 protocol-level error sanitization (unknown method/tool/action and
// duplicate request id must never echo client-controlled text).
// ---------------------------------------------------------------------------

struct MarkerSlowHandler {
    started: tokio::sync::mpsc::UnboundedSender<()>,
    cancelled: tokio::sync::mpsc::UnboundedSender<()>,
}

impl ToolHandler for MarkerSlowHandler {
    fn call<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> ToolFuture<'a> {
        Box::pin(async move {
            match call {
                ToolCall::InspectProject { .. } => {
                    let _ = self.started.send(());
                    cancel.cancelled().await;
                    let _ = self.cancelled.send(());
                    Err(ToolError::cancelled())
                }
                other => Err(ToolError::new("unexpected", format!("unexpected call: {other:?}"))),
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_protocol_errors_do_not_echo_client_method_tool_action_or_duplicate_id_text() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (cancelled_tx, mut cancelled_rx) = tokio::sync::mpsc::unbounded_channel();
        let handler = Arc::new(MarkerSlowHandler { started: started_tx, cancelled: cancelled_tx });
        let server = Arc::new(McpServer::with_handler(handler));
        let (mut client, handle) = start_in_process(server.clone());
        r05_initialize_in_process(&mut client).await;

        let method_marker = "B05_SERVER_METHOD_FREE_TEXT_MARKER";
        let unknown_method = rpc_call(&mut client, 10, method_marker, json!({})).await;
        assert_eq!(unknown_method["error"]["code"], json!(-32601));
        assert_eq!(unknown_method["error"]["message"], json!("Method not found"));
        assert!(!unknown_method.to_string().contains(method_marker));

        let tool_marker = "B05_TOOL_NAME_FREE_TEXT_MARKER";
        let unknown_tool = rpc_call(
            &mut client,
            11,
            "tools/call",
            json!({"name": tool_marker, "arguments": {}}),
        )
        .await;
        assert_eq!(unknown_tool["error"]["code"], json!(-32602));
        assert!(!unknown_tool.to_string().contains(tool_marker));

        let action_marker = "B05_ACTION_FREE_TEXT_MARKER";
        let unknown_action = rpc_call(
            &mut client,
            12,
            "tools/call",
            json!({
                "name": "project_task",
                "arguments": {"folder": "/tmp/r05-empty", "action": action_marker}
            }),
        )
        .await;
        assert_eq!(unknown_action["error"]["code"], json!(-32602));
        assert!(!unknown_action.to_string().contains(action_marker));

        let duplicate_id = format!("B05_ID_TEXT_MARKER_{}", Uuid::new_v4());
        client
            .send_value(&json!({
                "jsonrpc": "2.0",
                "id": duplicate_id,
                "method": "tools/call",
                "params": {
                    "name": "inspect_project",
                    "arguments": {"folder": "/slow"}
                }
            }))
            .await;
        tokio::time::timeout(R05_STAGE_DEADLINE, started_rx.recv())
            .await
            .expect("timeout waiting for slow request start")
            .expect("started");
        client
            .send_value(&json!({
                "jsonrpc": "2.0",
                "id": duplicate_id,
                "method": "ping",
                "params": {}
            }))
            .await;
        let duplicate_response = client.recv().await;
        assert_eq!(duplicate_response["id"], json!(duplicate_id));
        assert_eq!(duplicate_response["error"]["code"], json!(-32600));
        let duplicate_message = duplicate_response["error"]["message"]
            .as_str()
            .expect("duplicate id error message");
        assert_eq!(duplicate_message, "Invalid Request: 请求 id 仍在处理中");
        assert!(!duplicate_message.contains("B05_ID_TEXT_MARKER"));
        assert!(!duplicate_message.contains(": s:"));

        client
            .send_value(&notification(
                "notifications/cancelled",
                json!({"requestId": duplicate_id, "reason": "b05 duplicate test"}),
            ))
            .await;
        tokio::time::timeout(R05_STAGE_DEADLINE, cancelled_rx.recv())
            .await
            .expect("timeout waiting for slow request cancel")
            .expect("cancelled");
        let ping = rpc_call(&mut client, 50, "ping", json!({})).await;
        assert_eq!(ping["result"], json!({}));
        wait_in_flight(&server, 0).await;

        drop(client);
        let served = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("timeout awaiting protocol-error server EOF")
            .expect("server join");
        assert!(served.is_ok());
    })
    .await
    .expect("test exceeded total deadline");
}

// ---------------------------------------------------------------------------
// B05: cancel already requested before an already-committed request_id replay
// returns the original commit credential (protected commit wins), while a
// fresh request with the same cancelled token returns cancelled and writes
// nothing.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_cancel_already_requested_for_committed_replay_returns_commit_credential() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 已提交取消");
        let data = temp.path().join("data 已提交取消");
        let (project_id, v1_id, _) = r05_seed_v1(temp.path(), &workspace, &data).await;
        let folder = r05_folder_arg(&workspace);
        let handler = ApplicationHandler::new(data.clone());
        let input = json!({
            "project_id": project_id,
            "request_id": "r05-committed-before-cancel",
            "expected_revision": "v1",
            "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
            "proof": "none",
            "compact": true
        });
        let call = ToolCall::ProjectTask {
            folder: folder.clone(),
            action: ProjectTaskAction::Edit { input: input.clone() },
            job: false,
        };
        let committed = tokio::time::timeout(
            R05_STAGE_DEADLINE,
            handler.call(call.clone(), CancellationToken::new()),
        )
        .await
        .expect("timeout waiting for first commit")
        .expect("first commit failed");
        let v2_id = committed["commit"]["revision_id"].as_str().expect("v2 id").to_string();
        assert_eq!(committed["commit"]["revision_number"], 2);
        assert_ne!(v2_id, v1_id);
        let manifest_after_commit = r05_read_manifest(&data, &project_id).0;

        let already_cancelled = CancellationToken::new();
        already_cancelled.cancel();
        let replay = tokio::time::timeout(
            R05_STAGE_DEADLINE,
            handler.call(call, already_cancelled.clone()),
        )
        .await
        .expect("timeout waiting for cancelled replay")
        .expect("pre-cancelled replay of committed request_id must return commit credential");
        assert_eq!(replay["commit"]["committed"], json!(true));
        assert_eq!(replay["commit"]["revision_id"], json!(v2_id));
        assert_eq!(replay["commit"]["replayed"], json!(true));
        assert_eq!(r05_read_manifest(&data, &project_id).0, manifest_after_commit);

        let fresh_input = json!({
            "project_id": project_id,
            "request_id": "r05-fresh-cancelled",
            "expected_revision": v2_id,
            "operations": [{"op": "remove_range", "start_frame": 5, "end_frame": 8}],
            "proof": "none",
            "compact": true
        });
        let fresh_call = ToolCall::ProjectTask {
            folder,
            action: ProjectTaskAction::Edit { input: fresh_input },
            job: false,
        };
        let error = tokio::time::timeout(
            R05_STAGE_DEADLINE,
            handler.call(fresh_call, already_cancelled),
        )
        .await
        .expect("timeout waiting for fresh cancelled call")
        .expect_err("fresh request with cancelled token must be cancelled");
        assert_eq!(error.code, "cancelled");
        assert_eq!(r05_read_manifest(&data, &project_id).0, manifest_after_commit);
    })
    .await
    .expect("test exceeded total deadline");
}

// ---------------------------------------------------------------------------
// B05 import cancellation: child killed, temp/partial files cleaned, no asset
// or manifest/turn change. Transcribe cancellation: extraction child killed,
// no cache file/temp dir written.
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_import_preparation_cancel_kills_child_and_leaves_no_asset_or_temp() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 导入取消");
        let data = temp.path().join("data 导入取消");
        let (project_id, v1_id, _) = r05_seed_v1(temp.path(), &workspace, &data).await;
        let manifest_before = r05_read_manifest(&data, &project_id).0;
        let workspace_tree_before = r05_snapshot_tree(&workspace);
        let project_tree_before = r05_snapshot_tree(&data.join("projects").join(&project_id));

        let clip_relative = "待导入 素材 100%.mp4";
        fs::copy(temp.path().join("source-b05.mp4"), workspace.join(clip_relative))
            .expect("copy new clip into workspace");
        let workspace_tree_with_source = r05_snapshot_tree(&workspace);

        let guard = temp.path().join("import-pause-guard");
        let started = temp.path().join("import-started");
        let release = temp.path().join("import-release");
        let pid_file = temp.path().join("import-pid");
        let wrapper = r05_write_ffmpeg_wrapper(
            temp.path(),
            "slow-import-ffmpeg.sh",
            "scdet",
            Some(&guard),
            &started,
            &release,
            &pid_file,
        );
        let wrapper_str = wrapper.to_string_lossy().to_string();
        let mut child = ChildGuard::spawn_with_env(&data, &[("FFMPEG", &wrapper_str)]);
        r05_child_initialize(&mut child).await;
        fs::write(&guard, b"pause").expect("arm import latch");
        let job_id = r05_child_submit_job(
            &mut child,
            2,
            "project_task",
            json!({
                "folder": r05_folder_arg(&workspace),
                "action": "import",
                "job": true,
                "input": {"kind": "video", "path": clip_relative, "name": "待导入 素材"}
            }),
        );
        r05_wait_until(
            tokio::time::Instant::now() + R05_STAGE_DEADLINE,
            "ffmpeg scdet import preparation latch",
            || started.exists() && pid_file.exists(),
        )
        .await;
        let (is_error, cancelled) =
            r05_child_tool(&mut child, 3, "job_cancel", json!({"job_id": job_id}));
        assert!(!is_error);
        assert_eq!(cancelled["state"], "cancelled", "import cancel: {cancelled}");
        let finished_at = cancelled["finished_at"].clone();
        assert!(finished_at.is_u64());
        assert!(cancelled["result"].is_null());
        assert!(cancelled["error"].is_null());
        r05_wait_pid_gone(&pid_file, Duration::from_secs(5)).await;
        fs::remove_file(&guard).expect("disarm import latch");

        assert_eq!(
            r05_read_manifest(&data, &project_id).0,
            manifest_before,
            "import cancel changed manifest/assets/turns"
        );
        let (_, manifest) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest["assets"].as_array().unwrap().len(), 1);
        assert_eq!(manifest["revisions"].as_array().unwrap().len(), 1);
        assert_eq!(manifest["current"], json!(v1_id));
        assert_eq!(
            r05_snapshot_tree(&workspace),
            workspace_tree_with_source,
            "import cancel changed workspace outside the pre-existing source clip"
        );
        assert_eq!(
            r05_snapshot_tree(&data.join("projects").join(&project_id)),
            project_tree_before,
            "import cancel left temp/partial media or state changes"
        );
        assert_ne!(r05_snapshot_tree(&workspace), workspace_tree_before);

        let (_, repeated) =
            r05_child_tool(&mut child, 4, "job_cancel", json!({"job_id": job_id}));
        assert_eq!(repeated["state"], "cancelled");
        assert_eq!(repeated["finished_at"], finished_at);
        let (exit_status, _, stderr) = child.finish();
        assert!(exit_status.success(), "server exit after import cancel: {exit_status:?}");
        assert!(stderr.is_empty(), "default stderr must stay quiet: {stderr:?}");
    })
    .await
    .expect("test exceeded total deadline");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_transcribe_cancel_kills_extraction_child_and_leaves_no_cache() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 转写取消");
        let data = temp.path().join("data 转写取消");
        let (project_id, v1_id, _) = r05_seed_v1(temp.path(), &workspace, &data).await;
        let manifest_before = r05_read_manifest(&data, &project_id).0;
        let project_dir = data.join("projects").join(&project_id);
        let project_tree_before = r05_snapshot_tree(&project_dir);

        let fake_model = temp.path().join("fake-model.bin");
        fs::write(&fake_model, b"fake model bytes").expect("write fake model");
        let fake_whisper = temp.path().join("fake-whisper.sh");
        fs::write(&fake_whisper, "#!/bin/sh\nexit 1\n").expect("write fake whisper");
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&fake_whisper, fs::Permissions::from_mode(0o755))
            .expect("chmod fake whisper");

        let guard = temp.path().join("transcribe-pause-guard");
        let started = temp.path().join("transcribe-started");
        let release = temp.path().join("transcribe-release");
        let pid_file = temp.path().join("transcribe-pid");
        let wrapper = r05_write_ffmpeg_wrapper(
            temp.path(),
            "slow-transcribe-ffmpeg.sh",
            "audio.wav",
            Some(&guard),
            &started,
            &release,
            &pid_file,
        );
        let wrapper_str = wrapper.to_string_lossy().to_string();
        let model_str = fake_model.to_string_lossy().to_string();
        let whisper_str = fake_whisper.to_string_lossy().to_string();
        let mut child = ChildGuard::spawn_with_env(
            &data,
            &[
                ("FFMPEG", &wrapper_str),
                ("CUTLINE_WHISPER_BIN", &whisper_str),
                ("CUTLINE_WHISPER_MODEL", &model_str),
                ("CUTLINE_WHISPER_MODEL_VERSION", "fake-b05-v1"),
            ],
        );
        r05_child_initialize(&mut child).await;
        fs::write(&guard, b"pause").expect("arm transcribe latch");
        let job_id = r05_child_submit_job(
            &mut child,
            2,
            "project_task",
            json!({
                "folder": r05_folder_arg(&workspace),
                "action": "transcribe",
                "job": true,
                "input": {"target": "timeline", "id": v1_id, "compact": true}
            }),
        );
        r05_wait_until(
            tokio::time::Instant::now() + R05_STAGE_DEADLINE,
            "ffmpeg audio extraction latch before cancellation",
            || started.exists() && pid_file.exists(),
        )
        .await;
        let (is_error, cancelled) =
            r05_child_tool(&mut child, 3, "job_cancel", json!({"job_id": job_id}));
        assert!(!is_error);
        assert_eq!(cancelled["state"], "cancelled", "transcribe cancel: {cancelled}");
        let finished_at = cancelled["finished_at"].clone();
        assert!(finished_at.is_u64());
        assert!(cancelled["result"].is_null());
        assert!(cancelled["error"].is_null());
        r05_wait_pid_gone(&pid_file, Duration::from_secs(5)).await;
        fs::remove_file(&guard).expect("disarm transcribe latch");

        assert_eq!(
            r05_read_manifest(&data, &project_id).0,
            manifest_before,
            "transcribe cancel changed manifest"
        );
        let transcript_cache = project_dir
            .join("revisions")
            .join(&v1_id)
            .join("transcript.json");
        assert!(
            !transcript_cache.exists(),
            "cancelled transcribe must not write its cache"
        );
        assert_eq!(
            r05_snapshot_tree(&project_dir),
            project_tree_before,
            "transcribe cancel left cache temp or staged files"
        );

        let (_, repeated) =
            r05_child_tool(&mut child, 4, "job_cancel", json!({"job_id": job_id}));
        assert_eq!(repeated["state"], "cancelled");
        assert_eq!(repeated["finished_at"], finished_at);
        let (exit_status, _, stderr) = child.finish();
        assert!(exit_status.success(), "server exit after transcribe cancel: {exit_status:?}");
        assert!(stderr.is_empty(), "default stderr must stay quiet: {stderr:?}");
    })
    .await
    .expect("test exceeded total deadline");
}

// ---------------------------------------------------------------------------
// B05 rework round 2: request lifecycle / shutdown / early cancellation and
// compact job-result authority regression tests.
// ---------------------------------------------------------------------------

struct DropNotice(tokio::sync::mpsc::UnboundedSender<()>);

impl Drop for DropNotice {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// Handler that blocks inside `prepare_job` without honoring the cancellation
/// token itself, so the server-side select/cancel binding is what drops it.
struct PrepareGateHandler {
    inner: Arc<ApplicationHandler>,
    entered: tokio::sync::mpsc::UnboundedSender<()>,
    dropped: tokio::sync::mpsc::UnboundedSender<()>,
    call_called: Arc<AtomicBool>,
}

impl ToolHandler for PrepareGateHandler {
    fn call<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> ToolFuture<'a> {
        Box::pin(async move {
            self.call_called.store(true, Ordering::SeqCst);
            self.inner.call(call, cancel).await
        })
    }

    fn prepare_job<'a>(&'a self, call: ToolCall, _cancel: CancellationToken) -> PrepareJobFuture<'a> {
        let entered = self.entered.clone();
        let dropped = self.dropped.clone();
        Box::pin(async move {
            let _notice = DropNotice(dropped);
            let _ = entered.send(());
            std::future::pending::<()>().await;
            Ok(call)
        })
    }
}

/// Handler that gates the response after a real import call completed (asset
/// already in manifest), mirroring the review's compact import probe.
struct ImportGateHandler {
    inner: Arc<ApplicationHandler>,
    started: tokio::sync::mpsc::UnboundedSender<()>,
    release: tokio::sync::watch::Receiver<bool>,
}

impl ToolHandler for ImportGateHandler {
    fn call<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> ToolFuture<'a> {
        Box::pin(async move {
            let is_import = matches!(
                &call,
                ToolCall::ProjectTask {
                    action: ProjectTaskAction::Import { .. },
                    ..
                }
            );
            let result = self.inner.call(call, cancel).await;
            if is_import {
                let _ = self.started.send(());
                let mut release = self.release.clone();
                let _ = release.wait_for(|value| *value).await;
            }
            result
        })
    }

    fn prepare_job<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> PrepareJobFuture<'a> {
        self.inner.prepare_job(call, cancel)
    }
}

struct CallCountHandler {
    inner: Arc<ApplicationHandler>,
    call_called: Arc<AtomicBool>,
}

impl ToolHandler for CallCountHandler {
    fn call<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> ToolFuture<'a> {
        Box::pin(async move {
            self.call_called.store(true, Ordering::SeqCst);
            self.inner.call(call, cancel).await
        })
    }

    fn prepare_job<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> PrepareJobFuture<'a> {
        self.inner.prepare_job(call, cancel)
    }
}

struct TranscribePinHandler {
    inner: Arc<ApplicationHandler>,
    started: tokio::sync::mpsc::UnboundedSender<(bool, String)>,
    release: tokio::sync::watch::Receiver<bool>,
}

impl ToolHandler for TranscribePinHandler {
    fn call<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> ToolFuture<'a> {
        Box::pin(async move {
            match &call {
                ToolCall::ProjectTask {
                    action: ProjectTaskAction::Transcribe { target, id, .. },
                    ..
                } => {
                    let timeline = matches!(target, Some(TaskSampleTarget::Timeline));
                    let _ = self
                        .started
                        .send((timeline, id.clone().unwrap_or_default()));
                    let mut release = self.release.clone();
                    let _ = release.wait_for(|value| *value).await;
                    Ok(json!({
                        "ok": true,
                        "command": "project.task",
                        "action": "transcribe",
                        "summary": "pinned transcribe",
                        "result": {"ok": true, "engine": "fake-pinned"}
                    }))
                }
                _ => self.inner.call(call, cancel).await,
            }
        })
    }

    fn prepare_job<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> PrepareJobFuture<'a> {
        self.inner.prepare_job(call, cancel)
    }
}

async fn r05_open_empty_project(workspace: &Path, data: &Path) -> String {
    fs::create_dir_all(workspace).expect("create workspace");
    let server = Arc::new(McpServer::new(data.to_path_buf()));
    let (mut client, handle) = start_in_process(server);
    r05_initialize_in_process(&mut client).await;
    let (is_error, opened) = tool_call(
        &mut client,
        2,
        "project_task",
        json!({"folder": r05_folder_arg(workspace), "action": "open"}),
    )
    .await;
    assert!(!is_error, "empty project open failed: {opened}");
    let project_id = opened["project"]["id"].as_str().expect("project id").to_string();
    drop(client);
    let served = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("timeout awaiting empty-project seed EOF")
        .expect("empty-project seed join");
    assert!(served.is_ok());
    project_id
}

/// Review probe A: request line followed immediately by EOF; the spawned
/// request task must observe closed/cancelled admission and never create a job
/// or commit v2 (deterministic on a current-thread runtime with preloaded IO).
#[tokio::test(flavor = "current_thread")]
async fn r05_eof_before_preloaded_job_request_task_creates_no_job_or_version() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 EOF预载");
        let data = temp.path().join("data EOF预载");
        let (project_id, v1_id, _) = r05_seed_v1(temp.path(), &workspace, &data).await;
        let manifest_before = r05_read_manifest(&data, &project_id).0;
        let workspace_tree_before = r05_snapshot_tree(&workspace);
        let project_tree_before = r05_snapshot_tree(&data.join("projects").join(&project_id));
        let request = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "project_task",
                "arguments": {
                    "folder": r05_folder_arg(&workspace),
                    "action": "apply_edit",
                    "job": true,
                    "input": r05_edit_remove_input(&project_id, "r05-eof-preloaded", false)
                }
            }
        });
        let payload = format!("{request}\n");
        let (mut client_writer, server_reader) = tokio::io::duplex(64 * 1024);
        client_writer
            .write_all(payload.as_bytes())
            .await
            .expect("preload request");
        client_writer.flush().await.expect("flush preloaded request");
        client_writer.shutdown().await.expect("preload EOF");
        let server = Arc::new(McpServer::new(data.clone()));
        let served = tokio::time::timeout(
            Duration::from_secs(10),
            server.serve(server_reader, tokio::io::sink(), false),
        )
        .await
        .expect("timeout serving preloaded EOF request")
        .expect("serve preloaded EOF request");
        assert_eq!(served, ());
        assert_eq!(
            r05_read_manifest(&data, &project_id).0,
            manifest_before,
            "EOF before request task created/changed version"
        );
        let (_, manifest) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest["revisions"].as_array().unwrap().len(), 1);
        assert_eq!(manifest["current"], json!(v1_id));
        assert_eq!(r05_snapshot_tree(&workspace), workspace_tree_before);
        assert_eq!(
            r05_snapshot_tree(&data.join("projects").join(&project_id)),
            project_tree_before
        );
    })
    .await
    .expect("test exceeded total deadline");
}

/// Review probe B: request line, cancellations notification, then ping are
/// preloaded before the server runs. The early notification must cancel the
/// request before it can create a job; only ping's response may be emitted.
#[tokio::test(flavor = "current_thread")]
async fn r05_protocol_notification_preloaded_before_job_request_task_creates_no_job() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 通知预载");
        let data = temp.path().join("data 通知预载");
        let (project_id, v1_id, _) = r05_seed_v1(temp.path(), &workspace, &data).await;
        let manifest_before = r05_read_manifest(&data, &project_id).0;
        let workspace_tree_before = r05_snapshot_tree(&workspace);
        let project_tree_before = r05_snapshot_tree(&data.join("projects").join(&project_id));
        let request = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "project_task",
                "arguments": {
                    "folder": r05_folder_arg(&workspace),
                    "action": "apply_edit",
                    "job": true,
                    "input": r05_edit_remove_input(&project_id, "r05-notif-preloaded", false)
                }
            }
        });
        let notification = notification(
            "notifications/cancelled",
            json!({"requestId": 2, "reason": "preloaded early cancel"}),
        );
        let ping = json!({"jsonrpc": "2.0", "id": 50, "method": "ping", "params": {}});
        let payload = format!("{request}\n{notification}\n{ping}\n");
        let (mut client_writer, server_reader) = tokio::io::duplex(64 * 1024);
        let (server_writer, client_reader) = tokio::io::duplex(64 * 1024);
        client_writer
            .write_all(payload.as_bytes())
            .await
            .expect("preload request/notification/ping");
        client_writer.flush().await.expect("flush preloaded lines");
        let server = Arc::new(McpServer::new(data.clone()));
        let handle = tokio::spawn(async move {
            server.serve(server_reader, server_writer, false).await
        });
        let mut reader = AsyncBufReader::new(client_reader);
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("timeout waiting for ping response")
            .expect("read ping response");
        assert!(read > 0, "unexpected EOF waiting for ping response");
        let response: Value = serde_json::from_str(line.trim_end()).expect("ping response JSON");
        assert_eq!(
            response["id"],
            json!(50),
            "early-cancelled job request must not emit a response/job: {response}"
        );
        assert_eq!(response["result"], json!({}));
        drop(client_writer);
        let served = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("timeout awaiting preloaded notification server EOF")
            .expect("server join");
        assert!(served.is_ok());
        assert_eq!(
            r05_read_manifest(&data, &project_id).0,
            manifest_before,
            "early notification still created/changed version"
        );
        let (_, manifest) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest["revisions"].as_array().unwrap().len(), 1);
        assert_eq!(manifest["current"], json!(v1_id));
        assert_eq!(r05_snapshot_tree(&workspace), workspace_tree_before);
        assert_eq!(
            r05_snapshot_tree(&data.join("projects").join(&project_id)),
            project_tree_before
        );
    })
    .await
    .expect("test exceeded total deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_eof_during_prepare_job_gate_drops_preparation_without_job_or_write() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 EOF准备门");
        let data = temp.path().join("data EOF准备门");
        let (project_id, v1_id, _) = r05_seed_v1(temp.path(), &workspace, &data).await;
        let manifest_before = r05_read_manifest(&data, &project_id).0;
        let workspace_tree_before = r05_snapshot_tree(&workspace);
        let project_tree_before = r05_snapshot_tree(&data.join("projects").join(&project_id));
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let (dropped_tx, mut dropped_rx) = tokio::sync::mpsc::unbounded_channel();
        let call_called = Arc::new(AtomicBool::new(false));
        let handler = Arc::new(PrepareGateHandler {
            inner: Arc::new(ApplicationHandler::new(data.clone())),
            entered: entered_tx,
            dropped: dropped_tx,
            call_called: call_called.clone(),
        });
        let server = Arc::new(McpServer::with_handler(handler));
        let (mut client, handle) = start_in_process(server);
        r05_initialize_in_process(&mut client).await;
        client
            .send_value(&request(
                2,
                "tools/call",
                json!({
                    "name": "project_task",
                    "arguments": {
                        "folder": r05_folder_arg(&workspace),
                        "action": "apply_edit",
                        "job": true,
                        "input": r05_edit_remove_input(&project_id, "r05-eof-prepare-gate", false)
                    }
                }),
            ))
            .await;
        tokio::time::timeout(R05_STAGE_DEADLINE, entered_rx.recv())
            .await
            .expect("timeout waiting for prepare_job gate entry")
            .expect("prepare entered");
        drop(client); // EOF while request is gated inside prepare_job
        tokio::time::timeout(R05_STAGE_DEADLINE, dropped_rx.recv())
            .await
            .expect("timeout waiting for prepare_job future drop")
            .expect("prepare dropped");
        let served = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("timeout awaiting EOF prepare-gate server")
            .expect("server join");
        assert!(served.is_ok(), "server failed after EOF prepare gate: {served:?}");
        assert!(!call_called.load(Ordering::SeqCst), "backend call happened after EOF");
        assert_eq!(r05_read_manifest(&data, &project_id).0, manifest_before);
        let (_, manifest) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest["revisions"].as_array().unwrap().len(), 1);
        assert_eq!(manifest["current"], json!(v1_id));
        assert_eq!(r05_snapshot_tree(&workspace), workspace_tree_before);
        assert_eq!(
            r05_snapshot_tree(&data.join("projects").join(&project_id)),
            project_tree_before
        );
    })
    .await
    .expect("test exceeded total deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_notification_during_prepare_job_gate_drops_preparation_without_job_or_write() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 通知准备门");
        let data = temp.path().join("data 通知准备门");
        let (project_id, v1_id, _) = r05_seed_v1(temp.path(), &workspace, &data).await;
        let manifest_before = r05_read_manifest(&data, &project_id).0;
        let workspace_tree_before = r05_snapshot_tree(&workspace);
        let project_tree_before = r05_snapshot_tree(&data.join("projects").join(&project_id));
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let (dropped_tx, mut dropped_rx) = tokio::sync::mpsc::unbounded_channel();
        let call_called = Arc::new(AtomicBool::new(false));
        let handler = Arc::new(PrepareGateHandler {
            inner: Arc::new(ApplicationHandler::new(data.clone())),
            entered: entered_tx,
            dropped: dropped_tx,
            call_called: call_called.clone(),
        });
        let server = Arc::new(McpServer::with_handler(handler));
        let (mut client, handle) = start_in_process(server);
        r05_initialize_in_process(&mut client).await;
        client
            .send_value(&request(
                2,
                "tools/call",
                json!({
                    "name": "project_task",
                    "arguments": {
                        "folder": r05_folder_arg(&workspace),
                        "action": "apply_edit",
                        "job": true,
                        "input": r05_edit_remove_input(&project_id, "r05-notif-prepare-gate", false)
                    }
                }),
            ))
            .await;
        tokio::time::timeout(R05_STAGE_DEADLINE, entered_rx.recv())
            .await
            .expect("timeout waiting for prepare_job gate entry")
            .expect("prepare entered");
        client
            .send_value(&notification(
                "notifications/cancelled",
                json!({"requestId": 2, "reason": "cancel while preparing job"}),
            ))
            .await;
        tokio::time::timeout(R05_STAGE_DEADLINE, dropped_rx.recv())
            .await
            .expect("timeout waiting for prepare_job future drop")
            .expect("prepare dropped");
        let ping = rpc_call(&mut client, 50, "ping", json!({})).await;
        assert_eq!(ping["result"], json!({}));
        drop(client);
        let served = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("timeout awaiting notification prepare-gate server EOF")
            .expect("server join");
        assert!(served.is_ok());
        assert!(!call_called.load(Ordering::SeqCst), "backend call happened after early notification");
        assert_eq!(r05_read_manifest(&data, &project_id).0, manifest_before);
        let (_, manifest) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest["revisions"].as_array().unwrap().len(), 1);
        assert_eq!(manifest["current"], json!(v1_id));
        assert_eq!(r05_snapshot_tree(&workspace), workspace_tree_before);
        assert_eq!(
            r05_snapshot_tree(&data.join("projects").join(&project_id)),
            project_tree_before
        );
    })
    .await
    .expect("test exceeded total deadline");
}

/// Review probe C: compact return string shapes must remain authoritative after
/// the real import asset is already in manifest; both compact=true and false.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_compact_import_delayed_cancel_keeps_committed_asset_and_completed_terminal() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        for compact in [true, false] {
            let temp = tempfile::tempdir().expect("tempdir");
            let workspace = temp.path().join(format!("工作区 紧凑导入 {compact}"));
            let data = temp.path().join(format!("data 紧凑导入 {compact}"));
            let (project_id, v1_id, _) = r05_seed_v1(temp.path(), &workspace, &data).await;
            fs::copy(
                temp.path().join("source-b05.mp4"),
                workspace.join("extra clip.mp4"),
            )
            .expect("copy second clip into workspace");
            let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
            let (release_tx, release_rx) = tokio::sync::watch::channel(false);
            let handler = Arc::new(ImportGateHandler {
                inner: Arc::new(ApplicationHandler::new(data.clone())),
                started: started_tx,
                release: release_rx,
            });
            let server = Arc::new(McpServer::with_handler(handler));
            let (mut client, handle) = start_in_process(server);
            r05_initialize_in_process(&mut client).await;
            let (is_error, submitted) = tool_call(
                &mut client,
                2,
                "project_task",
                json!({
                    "folder": r05_folder_arg(&workspace),
                    "action": "import",
                    "job": true,
                    "input": {
                        "kind": "video",
                        "path": "extra clip.mp4",
                        "name": "追加素材",
                        "compact": compact
                    }
                }),
            )
            .await;
            assert!(!is_error, "compact={compact} import submit failed: {submitted}");
            let job_id = submitted["job_id"].as_str().expect("job id").to_string();
            tokio::time::timeout(R05_STAGE_DEADLINE, started_rx.recv())
                .await
                .expect("timeout waiting for committed import response gate")
                .expect("import committed");
            let (manifest_committed_bytes, manifest_committed) =
                r05_read_manifest(&data, &project_id);
            assert_eq!(manifest_committed["assets"].as_array().unwrap().len(), 2);
            assert_eq!(manifest_committed["revisions"].as_array().unwrap().len(), 1);
            assert_eq!(manifest_committed["current"], json!(v1_id));

            let (is_error, pending) =
                tool_call(&mut client, 3, "job_cancel", json!({"job_id": job_id})).await;
            assert!(!is_error, "job_cancel failed: {pending}");
            assert_eq!(pending["state"], "running");
            assert_eq!(pending["cancel_requested"], json!(true));
            assert_eq!(pending["cancel_confirmation"], json!("pending_verification"));

            release_tx.send(true).expect("release import gate");
            let mut next_id = 4u64;
            let completed = wait_terminal(&mut client, &mut next_id, &job_id).await;
            assert_eq!(
                completed["state"], "completed",
                "compact={compact} committed import must not be cancelled: {completed}"
            );
            assert_eq!(completed["result"]["ok"], json!(true));
            assert_eq!(completed["result"]["action"], json!("import"));
            if compact {
                assert!(
                    completed["result"]["result"].as_str().is_some_and(|text| !text.is_empty()),
                    "compact import result string missing: {completed}"
                );
            } else {
                assert_eq!(completed["result"]["result"]["ok"], json!(true), "{completed}");
                assert_eq!(completed["result"]["result"]["alias"], json!("a2"), "{completed}");
            }
            let finished_at = completed["finished_at"].clone();
            assert!(finished_at.is_u64());
            let (_, repeated) =
                tool_call(&mut client, next_id, "job_cancel", json!({"job_id": job_id})).await;
            assert_eq!(repeated["state"], "completed");
            assert_eq!(repeated["finished_at"], finished_at);
            assert_eq!(repeated["result"], completed["result"]);
            let (_, manifest_after) = r05_read_manifest(&data, &project_id);
            assert_eq!(manifest_after["assets"].as_array().unwrap().len(), 2);
            assert_eq!(manifest_after["revisions"].as_array().unwrap().len(), 1);
            assert_eq!(
                r05_read_manifest(&data, &project_id).0,
                manifest_committed_bytes,
                "post-completion cancel/duplicate touched manifest"
            );
            drop(client);
            let served = tokio::time::timeout(Duration::from_secs(5), handle)
                .await
                .expect("timeout awaiting compact import server EOF")
                .expect("server join");
            assert!(served.is_ok());
        }
    })
    .await
    .expect("test exceeded total deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_compact_false_edit_delayed_cancel_keeps_authoritative_commit() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 对象编辑门");
        let data = temp.path().join("data 对象编辑门");
        let (project_id, v1_id, _) = r05_seed_v1(temp.path(), &workspace, &data).await;
        let (edit_started_tx, mut edit_started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (edit_release_tx, edit_release_rx) = tokio::sync::watch::channel(false);
        let (export_started_tx, _export_started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_export_release_tx, export_release_rx) = tokio::sync::watch::channel(false);
        let handler = Arc::new(ResponseGateHandler {
            inner: Arc::new(ApplicationHandler::new(data.clone())),
            edit_started: edit_started_tx,
            edit_release: edit_release_rx,
            export_started: export_started_tx,
            export_release: export_release_rx,
        });
        let server = Arc::new(McpServer::with_handler(handler));
        let (mut client, handle) = start_in_process(server);
        r05_initialize_in_process(&mut client).await;
        let mut input = r05_edit_remove_input(&project_id, "r05-gate-commit-object", false);
        input["compact"] = json!(false);
        let (is_error, submitted) = tool_call(
            &mut client,
            2,
            "project_task",
            json!({
                "folder": r05_folder_arg(&workspace),
                "action": "apply_edit",
                "job": true,
                "input": input
            }),
        )
        .await;
        assert!(!is_error, "submit failed: {submitted}");
        let job_id = submitted["job_id"].as_str().expect("job id").to_string();
        tokio::time::timeout(R05_STAGE_DEADLINE, edit_started_rx.recv())
            .await
            .expect("timeout waiting for committed object edit gate")
            .expect("edit started");
        let (_, manifest_committed) = r05_read_manifest(&data, &project_id);
        let v2_id = manifest_committed["current"].as_str().expect("v2 id").to_string();
        assert_ne!(v2_id, v1_id);
        let (_, pending) =
            tool_call(&mut client, 3, "job_cancel", json!({"job_id": job_id})).await;
        assert_eq!(pending["state"], "running");
        assert_eq!(pending["cancel_confirmation"], json!("pending_verification"));
        edit_release_tx.send(true).expect("release edit gate");
        let mut next_id = 4u64;
        let completed = wait_terminal(&mut client, &mut next_id, &job_id).await;
        assert_eq!(completed["state"], "completed");
        assert_eq!(completed["result"]["commit"]["revision_id"], json!(v2_id));
        assert_eq!(completed["result"]["commit"]["committed"], json!(true));
        assert_eq!(completed["result"]["commit"]["replayed"], json!(false));
        assert_eq!(completed["result"]["result"]["revision"]["number"], json!(2));
        let finished_at = completed["finished_at"].clone();
        let (_, repeated) =
            tool_call(&mut client, next_id, "job_cancel", json!({"job_id": job_id})).await;
        assert_eq!(repeated["state"], "completed");
        assert_eq!(repeated["finished_at"], finished_at);
        assert_eq!(repeated["result"]["commit"]["revision_id"], json!(v2_id));
        let (_, manifest) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest["revisions"].as_array().unwrap().len(), 2);
        assert_eq!(manifest["current"], json!(v2_id));
        drop(client);
        let served = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("timeout awaiting object edit server EOF")
            .expect("server join");
        assert!(served.is_ok());
    })
    .await
    .expect("test exceeded total deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_queued_transcribe_pins_current_target_before_execution() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 转写固定");
        let data = temp.path().join("data 转写固定");
        let (project_id, v1_id, _) = r05_seed_v1(temp.path(), &workspace, &data).await;
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let handler = Arc::new(TranscribePinHandler {
            inner: Arc::new(ApplicationHandler::new(data.clone())),
            started: started_tx,
            release: release_rx,
        });
        let server = Arc::new(McpServer::with_handler(handler));
        let (mut client, handle) = start_in_process(server);
        r05_initialize_in_process(&mut client).await;
        let (is_error, submitted) = tool_call(
            &mut client,
            2,
            "project_task",
            json!({
                "folder": r05_folder_arg(&workspace),
                "action": "transcribe",
                "job": true,
                "input": {"compact": true}
            }),
        )
        .await;
        assert!(!is_error, "transcribe job submit failed: {submitted}");
        let job_id = submitted["job_id"].as_str().expect("job id").to_string();
        let (is_timeline, pinned_id) = tokio::time::timeout(R05_STAGE_DEADLINE, started_rx.recv())
            .await
            .expect("timeout waiting for queued transcribe start")
            .expect("pinned transcribe target");
        assert!(is_timeline, "default transcribe target must pin timeline, got source");
        assert_eq!(pinned_id, v1_id, "queued transcribe must pin v1 UUID");

        let (is_error, edited) = tool_call(
            &mut client,
            3,
            "project_task",
            json!({
                "folder": r05_folder_arg(&workspace),
                "action": "apply_edit",
                "input": {
                    "project_id": project_id,
                    "request_id": "r05-pin-transcribe-v2",
                    "expected_revision": "v1",
                    "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
                    "proof": "none",
                    "compact": true
                }
            }),
        )
        .await;
        assert!(!is_error, "v2 edit failed: {edited}");
        let v2_id = edited["commit"]["revision_id"].as_str().expect("v2 id").to_string();
        assert_ne!(v2_id, v1_id);
        release_tx.send(true).expect("release transcribe gate");
        let mut next_id = 4u64;
        let completed = wait_terminal(&mut client, &mut next_id, &job_id).await;
        assert_eq!(completed["state"], "completed", "transcribe job: {completed}");
        assert_eq!(completed["result"]["action"], json!("transcribe"));
        assert_eq!(completed["result"]["result"]["ok"], json!(true));
        let (_, manifest) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest["revisions"].as_array().unwrap().len(), 2);
        assert_eq!(manifest["current"], json!(v2_id));
        drop(client);
        let served = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("timeout awaiting transcribe pin server EOF")
            .expect("server join");
        assert!(served.is_ok());
    })
    .await
    .expect("test exceeded total deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_queued_transcribe_without_pinnable_target_is_rejected_at_enqueue() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 空转写");
        let data = temp.path().join("data 空转写");
        let project_id = r05_open_empty_project(&workspace, &data).await;
        let manifest_before = r05_read_manifest(&data, &project_id).0;
        let workspace_tree_before = r05_snapshot_tree(&workspace);
        let call_called = Arc::new(AtomicBool::new(false));
        let handler = Arc::new(CallCountHandler {
            inner: Arc::new(ApplicationHandler::new(data.clone())),
            call_called: call_called.clone(),
        });
        let server = Arc::new(McpServer::with_handler(handler));
        let (mut client, handle) = start_in_process(server);
        r05_initialize_in_process(&mut client).await;
        let (is_error, submitted) = tool_call(
            &mut client,
            2,
            "project_task",
            json!({
                "folder": r05_folder_arg(&workspace),
                "action": "transcribe",
                "job": true,
                "input": {"compact": true}
            }),
        )
        .await;
        assert!(!is_error, "transcribe job submit failed: {submitted}");
        let job_id = submitted["job_id"].as_str().expect("job id").to_string();
        let mut next_id = 3u64;
        let terminal = wait_terminal(&mut client, &mut next_id, &job_id).await;
        assert_eq!(terminal["state"], "failed", "empty project transcribe: {terminal}");
        assert_eq!(terminal["error"]["code"], json!("action_failed"));
        assert_eq!(terminal["error"]["message"], json!("语音转写失败"));
        assert!(terminal["result"].is_null());
        assert!(!call_called.load(Ordering::SeqCst), "rejected transcribe must not call backend");
        assert_eq!(r05_read_manifest(&data, &project_id).0, manifest_before);
        let (_, manifest) = r05_read_manifest(&data, &project_id);
        assert_eq!(manifest["assets"].as_array().map(Vec::len), Some(0));
        assert_eq!(manifest["revisions"].as_array().map(Vec::len), Some(0));
        assert_eq!(r05_snapshot_tree(&workspace), workspace_tree_before);
        drop(client);
        let served = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("timeout awaiting transcribe reject server EOF")
            .expect("server join");
        assert!(served.is_ok());
    })
    .await
    .expect("test exceeded total deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_instructions_and_tool_descriptions_have_unescaped_cancel_confirmation() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let (started_tx, _started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (cancelled_tx, _cancelled_rx) = tokio::sync::mpsc::unbounded_channel();
        let handler = Arc::new(MarkerSlowHandler { started: started_tx, cancelled: cancelled_tx });
        let server = Arc::new(McpServer::with_handler(handler));
        let (mut client, handle) = start_in_process(server);
        let init = rpc_call(
            &mut client,
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "b05-instructions", "version": "0"}
            }),
        )
        .await;
        let instructions = init["result"]["instructions"].as_str().expect("instructions");
        for text in [instructions] {
            assert!(text.contains(r#"cancel_confirmation="pending_verification""#));
            assert!(!text.contains(r#"cancel_confirmation=\"pending_verification\""#));
        }
        let list = rpc_call(&mut client, 2, "tools/list", json!({})).await;
        for name in ["job_status", "job_cancel"] {
            let tool = list["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["name"] == json!(name))
                .unwrap_or_else(|| panic!("tool {name} missing"));
            let description = tool["description"].as_str().expect("description");
            assert!(description.contains(r#"cancel_confirmation="pending_verification""#));
            assert!(!description.contains(r#"cancel_confirmation=\"pending_verification\""#));
        }
        drop(client);
        let served = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("timeout awaiting instructions server EOF")
            .expect("server join");
        assert!(served.is_ok());
    })
    .await
    .expect("test exceeded total deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r05_eof_after_committed_compact_import_keeps_single_asset() {
    tokio::time::timeout(R05_DEADLINE, async {
        let _serial = r05_serial_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 EOF导入");
        let data = temp.path().join("data EOF导入");
        let (project_id, v1_id, _) = r05_seed_v1(temp.path(), &workspace, &data).await;
        let clip_relative = "eof extra clip.mp4";
        fs::copy(
            temp.path().join("source-b05.mp4"),
            workspace.join(clip_relative),
        )
        .expect("copy extra clip");
        let workspace_tree_before_import = r05_snapshot_tree(&workspace);
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let handler = Arc::new(ImportGateHandler {
            inner: Arc::new(ApplicationHandler::new(data.clone())),
            started: started_tx,
            release: release_rx,
        });
        let server = Arc::new(McpServer::with_handler(handler));
        let (mut client, handle) = start_in_process(server);
        r05_initialize_in_process(&mut client).await;
        let (is_error, submitted) = tool_call(
            &mut client,
            2,
            "project_task",
            json!({
                "folder": r05_folder_arg(&workspace),
                "action": "import",
                "job": true,
                "input": {"kind": "video", "path": clip_relative, "name": "EOF 追加", "compact": true}
            }),
        )
        .await;
        assert!(!is_error, "compact import submit failed: {submitted}");
        tokio::time::timeout(R05_STAGE_DEADLINE, started_rx.recv())
            .await
            .expect("timeout waiting for committed compact import gate")
            .expect("import committed");
        let (manifest_committed, committed) = r05_read_manifest(&data, &project_id);
        assert_eq!(committed["assets"].as_array().unwrap().len(), 2);
        assert_eq!(committed["revisions"].as_array().unwrap().len(), 1);
        assert_eq!(committed["current"], json!(v1_id));
        drop(client); // EOF while response is gated after committed import
        let served = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("timeout awaiting committed import EOF")
            .expect("server join");
        assert!(served.is_ok());
        let _ = release_tx;
        let (manifest_after, after) = r05_read_manifest(&data, &project_id);
        assert_eq!(
            manifest_after, manifest_committed,
            "EOF after committed import changed manifest (duplicate or rollback)"
        );
        assert_eq!(after["assets"].as_array().unwrap().len(), 2);
        assert_eq!(after["revisions"].as_array().unwrap().len(), 1);
        assert_eq!(after["current"], json!(v1_id));
        assert_eq!(
            r05_snapshot_tree(&workspace),
            workspace_tree_before_import,
            "EOF after committed import duplicated/changed workspace files"
        );
    })
    .await
    .expect("test exceeded total deadline");
}

// ---------------------------------------------------------------------------
// G1 cli.rs help documentation rework: keep `cutline mcp --help` aligned with
// the frozen B03/B04/B05 MCP behavior and initialize/tools contracts.
// ---------------------------------------------------------------------------

#[test]
fn r05_g1_cli_mcp_help_matches_frozen_contract_and_has_no_stale_text() {
    let _serial = r05_serial_guard();
    let mut command = Command::new(env!("CARGO_BIN_EXE_cutline"));
    command.args(["mcp", "--help"]);
    let (status, stdout, stderr) =
        r05_run_command(command, "cutline mcp --help", Duration::from_secs(10));
    assert!(status.success(), "cutline mcp --help failed: {status:?}");
    assert!(stderr.is_empty(), "cutline mcp --help wrote stderr: {stderr:?}");
    let help = String::from_utf8(stdout).expect("help stdout UTF-8");
    for needle in [
        // Seven tools + preserved surface/usage/limits contract.
        "cutline mcp serve [--data <dir>] [--verbose]",
        "stdout carries only protocol JSON",
        "silent unless --verbose",
        "not pure read-only",
        "explicit null is\n  rejected with -32602",
        "2 MiB",
        "32 MiB",
        "8 MiB",
        "64 jobs",
        "result_too_large",
        "job_limit_exceeded",
        "not including the trailing newline",
        "no arbitrary shell",
        "Final Cut Pro",
        "not been validated by importing into Final Cut Pro",
        "project_open",
        "project_locate",
        "inspect_project",
        "export_timeline",
        "project_task",
        "job_status",
        "job_cancel",
        // project_open reopen / explicit import semantics.
        "first open of an unbound project syncs the workspace",
        "Reopening a bound project reuses the binding without rescanning",
        "action=\"import\"",
        // apply_edit identity + commit + images.
        "expected_revision",
        "request_id",
        "project_id",
        "current/latest",
        "commit",
        "replayed",
        "images_omitted",
        "retrieval",
        // Preview five states, authority, trust/TOCTOU/hard links.
        "saved/pending/generating/playable/failed",
        "non-symlink",
        "preview retry=true",
        "preview_missing",
        "untrusted_preview_path",
        "preview_permission_error",
        "preview_io_error",
        "private",
        "TOCTOU",
        "hard links",
        // Export overwrite/protection/format boundaries.
        "output_exists",
        "overwrite=true",
        "known export",
        "recorded identity",
        "SHA-256",
        "general overwrite switch",
        "do not trigger the preview",
        "worker or FFmpeg",
        "MP4 only copies the fixed revision",
        "without re-encoding",
        "FCPXML remains unverified in Final Cut Pro",
        // Async job terminal/cancel/credential/pending_verification/pinning.
        "job=true",
        "queued",
        "zero backend invocation, zero version and zero export",
        "completed",
        "commit credential",
        "fixed version/artifact",
        "never falsely cancelled/null",
        "cancel_requested=true",
        "pending_verification",
        "finished_at",
        "result.ok=false",
        "preview_failed",
        "result.commit",
        "pinned at enqueue",
        // Protocol sanitization.
        "-32601",
        "-32602",
        "-32600",
        "do not echo client-supplied",
        // Fixed local transcription policy.
        "fixed local policy",
        "will not call cloud transcription or download models",
        "local_backend_unavailable",
        "local_model_unavailable",
        "action_failed",
        "explicit_cloud",
    ] {
        assert!(
            help.contains(needle),
            "cutline mcp --help missing expected contract text {needle:?}"
        );
    }
    for stale in [
        "Creates/binds a project and syncs its workspace",
        "Cancel an active job in this server session (idempotent).",
        "B05 后续",
        "留 G1 核验",
        "不保证取消即无版本",
        "取消语义仍由 B05 跟进",
        "不得宣称取消即无版本",
        "当前不保证“取消即无版本”",
    ] {
        assert!(
            !help.contains(stale),
            "cutline mcp --help contains stale text {stale:?}"
        );
    }
}
