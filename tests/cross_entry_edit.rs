//! B08: desktop/owner service, standalone MCP and CLI alternating on the same
//! project (K4/R06). Real multi-process, owner-channel routing, cancellation,
//! SIGKILL/restart replay, desktop API edits/SSE, concurrency, auth/bounds and
//! standalone fallback.
//!
//! Unix-gated like tests/store_owner.rs: the production owner channel on
//! Linux/macOS uses a private Unix socket. Windows named-pipe behavior remains
//! static/unverified in this round.
#![cfg(unix)]

#[path = "support/desktop_edit.rs"]
mod desktop_edit;

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead as _, BufReader, Read as _, Write as _},
    net::{Shutdown, TcpStream},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use cutline::{
    agent::Provider,
    api::App,
    media::{EngineStatus, Engines},
    mcp::tools::{ProjectTaskAction, TaskImportKind, TaskSampleTarget, ToolCall},
    session::transport::{TransportConfig, owner::{
    OWNER_MAX_ACTIVE_REQUESTS, OWNER_METHOD_REQUEST_CANCEL, OWNER_METHOD_TOOL_CALL,
    OWNER_PROTOCOL_VERSION, OwnerClient, OwnerConfig, OwnerError, OwnerServer,
    OwnerToolResult,
    }},
    store::Store,
};
use serde_json::{Value, json};
use uuid::Uuid;

const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const PROCESS_TIMEOUT: Duration = Duration::from_secs(180);

static SERIAL: StdMutex<()> = StdMutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

// The accept loop polls a nonblocking listener. On macOS the accepted
// stream inherits that flag, but the line readers need to wait for input.
fn accept_blocking_stream(listener: &UnixListener) -> std::io::Result<UnixStream> {
    let (stream, _) = listener.accept()?;
    stream.set_nonblocking(false)?;
    Ok(stream)
}

fn cutline_binary() -> PathBuf {
    match std::env::var_os("CUTLINE_BIN") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from(env!("CARGO_BIN_EXE_cutline")),
    }
}

fn clean_command() -> Command {
    let mut command = Command::new(cutline_binary());
    for key in [
        "CUTLINE_URL",
        "CUTLINE_INTERNAL_TOKEN",
        "CUTLINE_PROJECT_ID",
        "CUTLINE_DATA",
        "CUTLINE_PORT",
        "CUTLINE_PI_BIN",
        "OPENAI_API_KEY",
        "FFMPEG",
        "FFPROBE",
    ] {
        command.env_remove(key);
    }
    command
}

fn make_source_video(path: &Path) {
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-v",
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
        ])
        .arg(path)
        .status()
        .expect("run ffmpeg");
    assert!(status.success(), "ffmpeg failed to create synthetic source");
}

fn wait_until(deadline: Duration, label: &str, mut check: impl FnMut() -> bool) {
    let started = Instant::now();
    loop {
        if check() {
            return;
        }
        if started.elapsed() >= deadline {
            panic!("timed out after {deadline:?} waiting for {label}");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_child_timeout(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let started = Instant::now();
    loop {
        match child.try_wait().expect("poll child") {
            Some(status) => return Some(status),
            None if started.elapsed() >= timeout => return None,
            None => thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn manifest_path(data: &Path, project_id: &str) -> PathBuf {
    data.join("projects").join(project_id).join("project.json")
}

fn manifest_bytes(data: &Path, project_id: &str) -> Vec<u8> {
    fs::read(manifest_path(data, project_id)).expect("read project.json")
}

fn read_manifest(data: &Path, project_id: &str) -> Value {
    serde_json::from_slice(&manifest_bytes(data, project_id)).expect("parse project.json")
}

fn snapshot_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, current: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(current) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            if meta.file_type().is_symlink() {
                out.insert(
                    format!("link:{rel}"),
                    fs::read_link(&path)
                        .unwrap_or_default()
                        .to_string_lossy()
                        .as_bytes()
                        .to_vec(),
                );
            } else if meta.is_dir() {
                out.insert(format!("dir:{rel}"), Vec::new());
                walk(root, &path, out);
            } else if meta.is_file() {
                out.insert(format!("file:{rel}"), fs::read(&path).unwrap_or_default());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

struct RealService {
    child: Child,
    stdin: Option<ChildStdin>,
    port: u16,
    endpoint: PathBuf,
    stderr_thread: Option<thread::JoinHandle<String>>,
}

impl RealService {
    fn start(data: &Path, envs: &[(&str, &str)]) -> Self {
        let mut command = clean_command();
        command
            .arg("--desktop")
            .env("CUTLINE_DATA", data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in envs {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("spawn cutline service");
        let stdout = child.stdout.take().expect("service stdout");
        let stderr = child.stderr.take().expect("service stderr");
        let stdin = child.stdin.take();
        let (line_tx, line_rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let _ = line_tx.send(line);
            let mut rest = Vec::new();
            let _ = reader.read_to_end(&mut rest);
        });
        let stderr_thread = thread::spawn(move || {
            let mut text = String::new();
            let mut reader = BufReader::new(stderr);
            let _ = reader.read_to_string(&mut text);
            text
        });
        let line = match line_rx.recv_timeout(Duration::from_secs(30)) {
            Ok(line) => line,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("service did not print ready line: {error}");
            }
        };
        let prefix = "Cutline: http://127.0.0.1:";
        let Some(port_text) = line.trim_end().strip_prefix(prefix) else {
            let _ = child.kill();
            let _ = child.wait();
            panic!("unexpected service ready line: {line:?}");
        };
        let port: u16 = port_text.parse().expect("service port");
        let channel_dir = cutline::session::transport::owner::owner_channel_dir(data)
            .expect("owner channel dir");
        let endpoint = channel_dir.join("cutline.sock");
        wait_until(Duration::from_secs(5), "owner endpoint", || endpoint.exists());
        Self { child, stdin, port, endpoint, stderr_thread: Some(stderr_thread) }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn stop_graceful(mut self) -> String {
        drop(self.stdin.take());
        let status = wait_child_timeout(&mut self.child, Duration::from_secs(20));
        assert!(status.is_some(), "service did not exit gracefully");
        if let Some(handle) = self.stderr_thread.take() {
            handle.join().unwrap_or_default()
        } else {
            String::new()
        }
    }

    fn force_kill(mut self) -> String {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.stderr_thread.take() {
            handle.join().unwrap_or_default()
        } else {
            String::new()
        }
    }
}

impl Drop for RealService {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

// ---------------------------------------------------------------------------
// MCP stdio client
// ---------------------------------------------------------------------------

#[allow(dead_code)]
#[derive(Debug)]
enum Reply {
    Rpc {
        code: i64,
        message: String,
    },
    Tool {
        is_error: bool,
        payload: Value,
        content: Vec<Value>,
    },
}

impl Reply {
    fn expect_ok(self, what: &str) -> (Value, Vec<Value>) {
        match self {
            Reply::Tool { is_error: false, payload, content } if payload["ok"] == json!(true) => {
                (payload, content)
            }
            other => panic!("{what}: expected ok tool result, got {other:?}"),
        }
    }

    fn expect_error(self, allowed: &[&str], what: &str) -> (Value, Vec<Value>) {
        match self {
            Reply::Tool { is_error: true, payload, content } => {
                let code = payload["error"]["code"].as_str().unwrap_or("");
                assert!(
                    allowed.contains(&code),
                    "{what}: expected {allowed:?}, got {code:?}: {payload}"
                );
                (payload, content)
            }
            other => panic!("{what}: expected tool business error {allowed:?}, got {other:?}"),
        }
    }
}

struct McpClient {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    stderr_thread: Option<thread::JoinHandle<String>>,
    next_id: u64,
    deadline: Instant,
}

impl McpClient {
    fn spawn(data: &Path) -> Self {
        Self::spawn_with_env(data, &[])
    }

    fn spawn_with_env(data: &Path, envs: &[(&str, &str)]) -> Self {
        let mut command = clean_command();
        for (key, value) in envs {
            command.env(key, value);
        }
        command
            .arg("mcp")
            .arg("serve")
            .arg("--data")
            .arg(data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn mcp");
        let stdin = child.stdin.take().expect("mcp stdin");
        let stdout = child.stdout.take().expect("mcp stdout");
        let stderr = child.stderr.take().expect("mcp stderr");
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(line.trim_end_matches(['\n', '\r']).to_string()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let stderr_thread = thread::spawn(move || {
            let mut text = String::new();
            let mut reader = BufReader::new(stderr);
            let _ = reader.read_to_string(&mut text);
            text
        });
        Self {
            child,
            stdin: Some(stdin),
            lines,
            stderr_thread: Some(stderr_thread),
            next_id: 1,
            deadline: Instant::now() + PROCESS_TIMEOUT,
        }
    }

    fn initialize(&mut self) {
        let response = self.rpc_call(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "b08-cross-entry", "version": "0"}
            }),
        );
        assert!(response.get("error").is_none(), "initialize failed: {response}");
        self.notify("notifications/initialized", json!({}));
    }

    fn write_value(&mut self, value: &Value) {
        let text = serde_json::to_string(value).expect("serialize rpc");
        let stdin = self.stdin.as_mut().expect("mcp stdin open");
        writeln!(stdin, "{text}").and_then(|_| stdin.flush()).expect("write rpc");
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.write_value(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn allocate_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn send_request(&mut self, id: u64, method: &str, params: Value) {
        self.write_value(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
    }

    fn recv_value(&mut self, timeout: Duration) -> Value {
        assert!(Instant::now() < self.deadline, "MCP total deadline exceeded");
        let line = self.lines.recv_timeout(timeout).expect("wait mcp line");
        serde_json::from_str(&line).unwrap_or_else(|error| panic!("mcp stdout not JSON ({error}): {line}"))
    }

    fn recv_for_id(&mut self, id: u64, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        let mut seen = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for response id {id}; seen={seen:?}");
            let value = self.recv_value(remaining);
            if value["id"] == json!(id) {
                return value;
            }
            seen.push(value);
        }
    }

    fn rpc_call(&mut self, method: &str, params: Value) -> Value {
        let id = self.allocate_id();
        self.send_request(id, method, params);
        self.recv_for_id(id, Duration::from_secs(60))
    }

    fn tool_call_value(response: Value) -> Reply {
        if let Some(error) = response.get("error") {
            return Reply::Rpc {
                code: error["code"].as_i64().unwrap_or(0),
                message: error["message"].as_str().unwrap_or("").to_string(),
            };
        }
        let result = &response["result"];
        let is_error = result["isError"].as_bool().expect("isError");
        let content = result["content"].as_array().expect("content").clone();
        let text = content
            .first()
            .and_then(|block| block["text"].as_str())
            .unwrap_or_else(|| panic!("missing text block: {response}"));
        let payload: Value = serde_json::from_str(text)
            .unwrap_or_else(|error| panic!("tool text not JSON ({error}): {text}"));
        Reply::Tool { is_error, payload, content }
    }

    fn tool_call(&mut self, name: &str, arguments: Value) -> Reply {
        let response = self.rpc_call("tools/call", json!({"name": name, "arguments": arguments}));
        Self::tool_call_value(response)
    }

    fn project_task(&mut self, folder: &str, action: &str, input: Option<Value>, job: bool) -> Reply {
        let mut arguments = json!({"folder": folder, "action": action});
        if let Some(input) = input {
            arguments["input"] = input;
        }
        if job {
            arguments["job"] = json!(true);
        }
        self.tool_call("project_task", arguments)
    }

    fn close_stdin(&mut self) {
        drop(self.stdin.take());
    }

    fn wait_exit(mut self, timeout: Duration) -> (ExitStatus, String) {
        drop(self.stdin.take());
        let Some(status) = wait_child_timeout(&mut self.child, timeout) else {
            let _ = self.child.kill();
            let _ = self.child.wait();
            panic!("mcp did not exit within {timeout:?}");
        };
        let stderr = self
            .stderr_thread
            .take()
            .map(|handle| handle.join().unwrap_or_default())
            .unwrap_or_default();
        (status, stderr)
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

// ---------------------------------------------------------------------------
// CLI / HTTP / SSE helpers
// ---------------------------------------------------------------------------

struct CliResult {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn run_cli(args: &[&str]) -> CliResult {
    let output = clean_command().args(args).output().expect("run cli");
    CliResult {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn parse_cli_success(run: &CliResult, label: &str) -> Value {
    assert_eq!(run.code, Some(0), "{label}: stderr={:?}", run.stderr);
    assert!(run.stderr.is_empty(), "{label}: stderr must be empty: {:?}", run.stderr);
    serde_json::from_str(run.stdout.trim_end()).expect("cli json")
}

fn parse_cli_error(run: &CliResult, label: &str) -> Value {
    assert_eq!(run.code, Some(1), "{label}: stdout={:?} stderr={:?}", run.stdout, run.stderr);
    assert!(run.stdout.is_empty(), "{label}: stdout must be empty");
    serde_json::from_str(run.stderr.trim_end()).expect("cli error json")
}

fn http_request(port: u16, method: &str, path: &str, body: Option<&Value>) -> (u16, String) {
    http_request_headers(port, method, path, body, &[])
}

fn http_request_headers(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&Value>,
    extra_headers: &[(&str, &str)],
) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect service http");
    stream.set_read_timeout(Some(HTTP_TIMEOUT)).ok();
    stream.set_write_timeout(Some(HTTP_TIMEOUT)).ok();
    let bytes = body.map(|value| serde_json::to_vec(value).expect("json body")).unwrap_or_default();
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nX-Cutline-Client: local\r\n"
    );
    for (key, value) in extra_headers {
        request.push_str(&format!("{key}: {value}\r\n"));
    }
    if body.is_some() {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", bytes.len()));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).expect("write http headers");
    if !bytes.is_empty() {
        stream.write_all(&bytes).expect("write http body");
    }
    stream.flush().ok();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).expect("read http response");
    let text = String::from_utf8_lossy(&response).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    (status, body.to_string())
}

fn http_json(port: u16, method: &str, path: &str, body: Option<&Value>) -> (u16, Value, String) {
    let (status, text) = http_request(port, method, path, body);
    let value = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, value, text)
}

struct SseListener {
    events: mpsc::Receiver<(u64, Value)>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl SseListener {
    fn start(port: u16, project_id: &str) -> Self {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect sse");
        stream.set_read_timeout(Some(Duration::from_millis(100))).ok();
        let path = format!("/api/projects/{project_id}/events");
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).expect("write sse request");
        stream.flush().ok();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = stop.clone();
        let (tx, events) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut raw = Vec::<u8>::new();
            let mut headers_end = None;
            let mut chunk = [0u8; 4096];
            while headers_end.is_none() {
                if stop_for_thread.load(Ordering::SeqCst) {
                    return;
                }
                match stream.read(&mut chunk) {
                    Ok(0) => return,
                    Ok(read) => raw.extend_from_slice(&chunk[..read]),
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        continue;
                    }
                    Err(_) => return,
                }
                headers_end = raw.windows(4).position(|window| window == b"\r\n\r\n").map(|pos| pos + 4);
            }
            let header_text = String::from_utf8_lossy(&raw[..headers_end.unwrap()]).to_ascii_lowercase();
            let chunked = header_text.contains("transfer-encoding: chunked");
            let mut pending = raw.split_off(headers_end.unwrap());
            let mut decoded = Vec::<u8>::new();
            let mut remaining_chunk: Option<usize> = None;
            let mut need_crlf = false;
            let mut sse_data = String::new();
            let mut counter = 0u64;
            loop {
                if stop_for_thread.load(Ordering::SeqCst) {
                    return;
                }
                if decoded.is_empty() && pending.is_empty() && !chunked {
                    match stream.read(&mut chunk) {
                        Ok(0) => return,
                        Ok(read) => decoded.extend_from_slice(&chunk[..read]),
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => return,
                    }
                } else if pending.is_empty() {
                    match stream.read(&mut chunk) {
                        Ok(0) => return,
                        Ok(read) => pending.extend_from_slice(&chunk[..read]),
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => return,
                    }
                }
                if chunked {
                    loop {
                        if remaining_chunk.is_none() {
                            let Some(pos) = pending.windows(2).position(|window| window == b"\r\n") else {
                                break;
                            };
                            let line = String::from_utf8_lossy(&pending[..pos]).to_string();
                            pending.drain(..pos + 2);
                            let size_text = line.split(';').next().unwrap_or("").trim();
                            let Ok(size) = usize::from_str_radix(size_text, 16) else {
                                return;
                            };
                            if size == 0 {
                                return;
                            }
                            remaining_chunk = Some(size);
                            need_crlf = false;
                        }
                        if need_crlf {
                            if pending.len() < 2 {
                                break;
                            }
                            pending.drain(..2);
                            remaining_chunk = None;
                            need_crlf = false;
                            continue;
                        }
                        let remaining = remaining_chunk.unwrap_or(0);
                        if remaining == 0 {
                            break;
                        }
                        if pending.is_empty() {
                            break;
                        }
                        let take = remaining.min(pending.len());
                        decoded.extend_from_slice(&pending[..take]);
                        pending.drain(..take);
                        let left = remaining - take;
                        if left == 0 {
                            remaining_chunk = Some(0);
                            need_crlf = true;
                        } else {
                            remaining_chunk = Some(left);
                        }
                    }
                } else {
                    let take = pending.len();
                    decoded.extend_from_slice(&pending[..take]);
                    pending.clear();
                }
                while let Some(pos) = decoded.iter().position(|&byte| byte == b'\n') {
                    let mut line = decoded.drain(..=pos).collect::<Vec<_>>();
                    line.pop();
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    let line = String::from_utf8_lossy(&line).into_owned();
                    if line.is_empty() {
                        if !sse_data.is_empty() {
                            counter += 1;
                            if let Ok(value) = serde_json::from_str::<Value>(&sse_data)
                                && tx.send((counter, value)).is_err()
                            {
                                return;
                            }
                            sse_data.clear();
                        }
                    } else if let Some(rest) = line.strip_prefix("data:") {
                        if !sse_data.is_empty() {
                            sse_data.push('\n');
                        }
                        sse_data.push_str(rest.trim());
                    }
                }
            }
        });
        Self { events, stop, handle: Some(handle) }
    }

    fn wait_event(&self, timeout: Duration, mut predicate: impl FnMut(&Value) -> bool) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for SSE event");
            let (_, value) = self.events.recv_timeout(remaining).expect("sse event");
            if predicate(&value) {
                return value;
            }
        }
    }
}

impl Drop for SseListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Project/edit helpers
// ---------------------------------------------------------------------------

struct ProjectFixture {
    project_id: String,
    v1_id: String,
    folder: String,
}

fn open_project(client: &mut McpClient, workspace: &Path) -> (String, String) {
    let folder = workspace.canonicalize().expect("canonical workspace");
    let folder = folder.to_str().expect("utf8 workspace").to_string();
    let opened = client
        .project_task(&folder, "open", None, false)
        .expect_ok("open workspace")
        .0;
    let project_id = opened["project"]["id"].as_str().expect("project id").to_string();
    (project_id, folder)
}

fn create_v1_with_caption(
    client: &mut McpClient,
    workspace: &Path,
    data: &Path,
    source: &Path,
) -> ProjectFixture {
    let (project_id, folder) = open_project(client, workspace);
    fs::copy(source, workspace.join("clip.mp4")).expect("copy clip");
    let imported = client
        .project_task(
            &folder,
            "import",
            Some(json!({"kind": "video", "path": "clip.mp4"})),
            false,
        )
        .expect_ok("import clip")
        .0;
    assert_eq!(imported["result"]["alias"], json!("a1"));
    assert_eq!(imported["result"]["asset"]["frames"], json!(50));
    let v1_reply = client
        .project_task(
            &folder,
            "apply_edit",
            Some(json!({
                "project_id": project_id,
                "request_id": "b08-v1",
                "expected_revision": null,
                "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 50}],
                "caption_ops": [{"op": "add", "start_frame": 10, "end_frame": 20, "text": "原字幕"}],
                "proof": "none",
                "compact": true
            })),
            false,
        )
        .expect_ok("create v1")
        .0;
    assert_eq!(v1_reply["commit"]["committed"], json!(true));
    assert_eq!(v1_reply["commit"]["replayed"], json!(false));
    assert_eq!(v1_reply["commit"]["preview_state"], json!("playable"));
    let v1_id = v1_reply["commit"]["revision_id"].as_str().expect("v1 id").to_string();
    assert_eq!(v1_reply["project"]["current_revision"]["id"], json!(v1_id));
    assert_eq!(v1_reply["project"]["current_revision"]["number"], json!(1));
    let manifest = read_manifest(data, &project_id);
    assert_eq!(manifest["revisions"][0]["captions"][0]["text"], json!("原字幕"));
    ProjectFixture { project_id, v1_id, folder }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn real_owner_routes_mcp_open_and_cli_locate_smoke() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let data = temp.path().join("data");
    let service = RealService::start(&data, &[]);
    let mut mcp = McpClient::spawn(&data);
    mcp.initialize();
    let (project_id, folder) = open_project(&mut mcp, &workspace);
    let located = run_cli(&["project", "locate", &folder, "--data", data.to_str().unwrap()]);
    let located = parse_cli_success(&located, "cli locate via owner");
    assert_eq!(located["project"]["id"], json!(project_id));
    let inspected = run_cli(&["inspect", &folder, "--data", data.to_str().unwrap(), "--compact"]);
    parse_cli_success(&inspected, "cli inspect via owner");
    let stderr = service.stop_graceful();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
    let (status, stderr) = mcp.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "mcp exit: {stderr}");
    assert!(stderr.is_empty(), "mcp stderr: {stderr}");
}

fn apply_edit_input(
    project_id: &str,
    request_id: &str,
    parent: Value,
    operations: Value,
    proof: &str,
    compact: bool,
) -> Value {
    json!({
        "project_id": project_id,
        "request_id": request_id,
        "expected_revision": parent,
        "operations": operations,
        "proof": proof,
        "compact": compact,
    })
}

fn wait_manifest_current(data: &Path, project_id: &str, expected_id: &str) -> Value {
    let mut last = Value::Null;
    wait_until(Duration::from_secs(30), "manifest current revision", || {
        last = read_manifest(data, project_id);
        last["current"].as_str() == Some(expected_id)
    });
    read_manifest(data, project_id)
}

fn wait_manifest_revision_count(data: &Path, project_id: &str, expected: usize) -> Value {
    let mut last = Value::Null;
    wait_until(Duration::from_secs(30), "manifest revision count", || {
        last = read_manifest(data, project_id);
        last["revisions"].as_array().map(Vec::len) == Some(expected)
    });
    read_manifest(data, project_id)
}

#[test]
fn real_owner_shared_project_desktop_edit_conflict_sse_protection_and_cli() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let service = RealService::start(&data, &[]);

    let mut mcp_a = McpClient::spawn(&data);
    mcp_a.initialize();
    let fixture = create_v1_with_caption(&mut mcp_a, &workspace, &data, &source);
    let project_id = fixture.project_id.clone();
    let v1_id = fixture.v1_id.clone();

    // Owner endpoint identity is the real service process, and a second MCP
    // process reuses the same bound project without rescanning/importing.
    let mut owner = OwnerClient::connect(&data).expect("connect owner");
    let ping = owner.ping().expect("owner ping");
    assert_eq!(ping.service_pid, service.pid());
    assert_eq!(ping.protocol_version, 1);
    assert_eq!(ping.read_only, true);

    let mut mcp_b = McpClient::spawn(&data);
    mcp_b.initialize();
    let reopened = mcp_b
        .project_task(&fixture.folder, "open", None, false)
        .expect_ok("second MCP open reuses owner project")
        .0;
    assert_eq!(reopened["project"]["id"], json!(project_id));
    assert_eq!(reopened["project"]["current_revision"]["id"], json!(v1_id));
    assert_eq!(reopened["project"]["version_count"], json!(1));
    let manifest = read_manifest(&data, &project_id);
    assert_eq!(manifest["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(manifest["assets"].as_array().unwrap().len(), 1);
    assert_eq!(manifest["revisions"][0]["captions"][0]["text"], json!("原字幕"));

    // Independent CLI routes through the same owner channel.
    let cli_locate = run_cli(&["project", "locate", &fixture.folder, "--data", data.to_str().unwrap()]);
    let cli_located = parse_cli_success(&cli_locate, "CLI locate");
    assert_eq!(cli_located["project"]["id"], json!(project_id));
    assert_eq!(cli_located["project"]["current_revision"]["id"], json!(v1_id));
    let cli_inspect = run_cli(&["inspect", &fixture.folder, "--data", data.to_str().unwrap()]);
    let cli_inspected = parse_cli_success(&cli_inspect, "CLI inspect");
    assert_eq!(cli_inspected["project"]["id"], json!(project_id));
    let assets = cli_inspected["content"]["assets"].as_array().expect("inspect assets");
    assert_eq!(assets.len(), 1);
    assert_eq!(assets[0]["alias"], json!("a1"));

    // SSE stream started before desktop edit; wait for the initial v1 event.
    let sse = SseListener::start(service.port, &project_id);
    sse.wait_event(Duration::from_secs(10), |value| {
        value["id"].as_str() == Some(project_id.as_str())
            && value["current"].as_str() == Some(v1_id.as_str())
    });

    // Desktop HTTP API manual caption edit creates v2 asynchronously.
    let (status, project_body, text) =
        http_json(service.port, "GET", &format!("/api/projects/{project_id}"), None);
    assert_eq!(status, 200, "GET project failed: {text}");
    let revision_one = project_body["revisions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|revision| revision["id"].as_str() == Some(v1_id.as_str()))
        .expect("v1 in desktop project");
    let mut captions = revision_one["captions"].as_array().cloned().expect("captions");
    assert_eq!(captions.len(), 1);
    captions[0]["text"] = json!("桌面人工改字");
    let (status, edit_body, text) = http_json(
        service.port,
        "POST",
        &format!("/api/projects/{project_id}/edits"),
        Some(&json!({
            "expected_revision": v1_id,
            "action": "captions",
            "captions": captions,
        })),
    );
    assert_eq!(status, 202, "desktop manual edit failed: {text} {edit_body}");
    let manifest_v2 = desktop_edit::wait_for_completion(&manifest_path(&data, &project_id), &edit_body);
    assert_eq!(manifest_v2["revisions"].as_array().map(Vec::len), Some(2));
    let v2_id = manifest_v2["revisions"][1]["id"].as_str().unwrap().to_string();
    assert_ne!(v2_id, v1_id);
    assert_eq!(manifest_v2["current"], json!(v2_id));
    assert_eq!(manifest_v2["revisions"][1]["parent"], json!(v1_id));
    assert_eq!(manifest_v2["revisions"][1]["captions"][0]["text"], json!("桌面人工改字"));
    let sse_v2 = sse.wait_event(Duration::from_secs(10), |value| {
        value["id"].as_str() == Some(project_id.as_str())
            && value["current"].as_str() == Some(v2_id.as_str())
    });
    assert_eq!(sse_v2["revisions"][1]["captions"][0]["text"], json!("桌面人工改字"));
    let protection_file = data
        .join("projects")
        .join(&project_id)
        .join("protections.json");
    assert!(protection_file.is_file(), "manual caption protection state must persist on disk");

    // Old-parent MCP submit is rejected with parent_conflict and zero writes.
    let manifest_before_conflict = manifest_bytes(&data, &project_id);
    let workspace_before_conflict = snapshot_tree(&workspace);
    let conflict_input = apply_edit_input(
        &project_id,
        "desktop-new-version-edit",
        json!(v1_id),
        json!([{"op": "remove_range", "start_frame": 30, "end_frame": 35}]),
        "none",
        true,
    );
    let conflict = mcp_b
        .project_task(&fixture.folder, "apply_edit", Some(conflict_input), false)
        .expect_error(&["parent_conflict"], "old parent apply_edit")
        .0;
    assert_eq!(conflict["ok"], json!(false));
    assert_eq!(manifest_bytes(&data, &project_id), manifest_before_conflict);
    assert_eq!(snapshot_tree(&workspace), workspace_before_conflict);
    assert_eq!(read_manifest(&data, &project_id)["revisions"].as_array().unwrap().len(), 2);

    // Lock a source range on v2 through the desktop HTTP API.
    let rev_v2 = manifest_v2["revisions"][1].clone();
    let clip_id = rev_v2["clips"][0]["id"].as_str().expect("clip id").to_string();
    let manifest_after_lock_before = manifest_bytes(&data, &project_id);
    let (status, lock_body, text) = http_json(
        service.port,
        "POST",
        &format!("/api/projects/{project_id}/protections/locks"),
        Some(&json!({
            "project_id": project_id,
            "expected_revision": v2_id,
            "request_id": "desktop-lock-1",
            "object": {"kind": "range", "clip": clip_id, "start_frame": 0, "end_frame": 5},
        })),
    );
    assert_eq!(status, 201, "desktop lock failed: {text} {lock_body}");
    assert!(lock_body["lock_id"].as_str().is_some(), "lock id missing: {lock_body}");
    assert_eq!(manifest_bytes(&data, &project_id), manifest_after_lock_before);

    // Same request_id that failed under the old parent is not burned: after
    // refreshing to v2 it commits exactly one v3 via the same owner process.
    let new_parent_input = apply_edit_input(
        &project_id,
        "desktop-new-version-edit",
        json!(v2_id),
        json!([{"op": "remove_range", "start_frame": 30, "end_frame": 35}]),
        "none",
        true,
    );
    let committed = mcp_a
        .project_task(&fixture.folder, "apply_edit", Some(new_parent_input.clone()), false)
        .expect_ok("new parent apply_edit")
        .0;
    assert_eq!(committed["commit"]["committed"], json!(true));
    assert_eq!(committed["commit"]["replayed"], json!(false));
    assert_eq!(committed["commit"]["revision_number"], json!(3));
    assert_eq!(committed["commit"]["preview_state"], json!("playable"));
    let v3_id = committed["commit"]["revision_id"].as_str().unwrap().to_string();
    let manifest_v3 = wait_manifest_current(&data, &project_id, &v3_id);
    assert_eq!(manifest_v3["revisions"].as_array().unwrap().len(), 3);
    assert_eq!(manifest_v3["revisions"][2]["parent"], json!(v2_id));
    assert_eq!(manifest_v3["revisions"][2]["captions"][0]["text"], json!("桌面人工改字"));
    assert_eq!(manifest_v3["revisions"][2]["frames"], json!(45));
    let v3_clips = manifest_v3["revisions"][2]["clips"].as_array().unwrap();
    assert_eq!(v3_clips.len(), 2);
    assert_eq!(v3_clips[0]["in_frame"], json!(0));
    assert_eq!(v3_clips[0]["out_frame"], json!(30));
    assert_eq!(v3_clips[1]["in_frame"], json!(35));
    assert_eq!(v3_clips[1]["out_frame"], json!(50));
    // Desktop receives the MCP commit through the existing SSE/event stream.
    let sse_v3 = sse.wait_event(Duration::from_secs(10), |value| {
        value["id"].as_str() == Some(project_id.as_str())
            && value["current"].as_str() == Some(v3_id.as_str())
    });
    assert_eq!(sse_v3["revisions"].as_array().unwrap().len(), 3);
    assert_eq!(sse_v3["revisions"][2]["captions"][0]["text"], json!("桌面人工改字"));

    // Replay of the same request_id returns the original v3 without a new version.
    let replay = mcp_b
        .project_task(&fixture.folder, "apply_edit", Some(new_parent_input), false)
        .expect_ok("replay new parent apply_edit")
        .0;
    assert_eq!(replay["commit"]["replayed"], json!(true));
    assert_eq!(replay["commit"]["revision_id"], json!(v3_id));
    assert_eq!(read_manifest(&data, &project_id)["revisions"].as_array().unwrap().len(), 3);

    // C03 protection enforced in the owner handler: locked range cannot be cut.
    let manifest_before_locked = manifest_bytes(&data, &project_id);
    let protection_file_before = fs::read(&protection_file).expect("protection bytes");
    let locked_input = apply_edit_input(
        &project_id,
        "mcp-cut-locked",
        json!(v3_id),
        json!([{"op": "remove_range", "start_frame": 0, "end_frame": 3}]),
        "none",
        true,
    );
    let locked_error = mcp_a
        .project_task(&fixture.folder, "apply_edit", Some(locked_input), false)
        .expect_error(&["invalid_edit"], "locked range edit")
        .0;
    assert_eq!(
        locked_error["error"]["details"]["protection_code"],
        json!("locked_region")
    );
    assert_eq!(
        locked_error["error"]["details"]["reason"],
        json!("locked_source_range_removed")
    );
    assert_eq!(manifest_bytes(&data, &project_id), manifest_before_locked);
    assert_eq!(fs::read(&protection_file).expect("protection bytes"), protection_file_before);
    assert_eq!(read_manifest(&data, &project_id)["revisions"].as_array().unwrap().len(), 3);

    // Desktop and CLI read the MCP commit and keep the manual caption/lock.
    let (status, project_final, text) =
        http_json(service.port, "GET", &format!("/api/projects/{project_id}"), None);
    assert_eq!(status, 200, "{text}");
    assert_eq!(project_final["current"], json!(v3_id));
    assert_eq!(project_final["revisions"][2]["captions"][0]["text"], json!("桌面人工改字"));
    let cli_final = parse_cli_success(
        &run_cli(&["project", "locate", &fixture.folder, "--data", data.to_str().unwrap()]),
        "CLI locate final",
    );
    assert_eq!(cli_final["project"]["current_revision"]["id"], json!(v3_id));
    assert_eq!(cli_final["project"]["version_count"], json!(3));

    drop(sse);
    let (status_a, stderr_a) = mcp_a.wait_exit(Duration::from_secs(10));
    assert!(status_a.success(), "mcp A exit: {stderr_a}");
    assert!(stderr_a.is_empty(), "mcp A stderr: {stderr_a}");
    let (status_b, stderr_b) = mcp_b.wait_exit(Duration::from_secs(10));
    assert!(status_b.success(), "mcp B exit: {stderr_b}");
    assert!(stderr_b.is_empty(), "mcp B stderr: {stderr_b}");
    let stderr = service.stop_graceful();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
}

fn raw_owner_request(endpoint: &Path, request: &Value) -> Value {
    let mut stream = UnixStream::connect(endpoint).expect("connect raw owner");
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(10))).ok();
    let mut line = serde_json::to_vec(request).expect("serialize raw request");
    line.push(b'\n');
    stream.write_all(&line).expect("write raw owner request");
    stream.flush().ok();
    let mut reader = BufReader::new(stream);
    let mut response = String::new();
    reader.read_line(&mut response).expect("read raw owner response");
    serde_json::from_str(response.trim_end()).expect("raw owner response json")
}

fn raw_owner_send_drop(endpoint: &Path, request: &Value) {
    let mut stream = UnixStream::connect(endpoint).expect("connect raw owner drop");
    let mut line = serde_json::to_vec(request).expect("serialize raw request");
    line.push(b'\n');
    stream.write_all(&line).expect("write raw owner request");
    stream.flush().ok();
    let _ = stream.shutdown(Shutdown::Both);
    drop(stream);
}

#[test]
fn owner_sigkill_restart_dropped_response_replay_and_standalone_retry() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let source_bytes = fs::read(&source).expect("source bytes");
    let service = RealService::start(&data, &[]);

    let mut mcp_c = McpClient::spawn(&data);
    mcp_c.initialize();
    let fixture = create_v1_with_caption(&mut mcp_c, &workspace, &data, &source);
    let project_id = fixture.project_id.clone();
    let v1_id = fixture.v1_id.clone();
    let folder = fixture.folder.clone();
    let canonical_data = fs::canonicalize(&data).expect("canonical data");
    let data_text = canonical_data.to_str().unwrap().to_string();

    // 1. Send a committed edit over the real owner socket and close the
    // connection immediately, simulating a lost response/disconnect.
    let dropped_input = apply_edit_input(
        &project_id,
        "dropped-response-v2",
        json!(v1_id),
        json!([{"op": "remove_range", "start_frame": 20, "end_frame": 25}]),
        "none",
        true,
    );
    let dropped_call = ToolCall::ProjectTask {
        folder: folder.clone(),
        action: ProjectTaskAction::Edit { input: dropped_input.clone() },
        job: false,
    };
    let dropped_request = json!({
        "id": 1,
        "method": OWNER_METHOD_TOOL_CALL,
        "params": {
            "protocol_version": OWNER_PROTOCOL_VERSION,
            "data_dir": data_text,
            "request_id": "b08-dropped-response",
            "call": serde_json::to_value(&dropped_call).expect("serialize tool call"),
        }
    });
    raw_owner_send_drop(&service.endpoint, &dropped_request);
    let manifest_v2 = wait_manifest_revision_count(&data, &project_id, 2);
    let v2_id = manifest_v2["revisions"][1]["id"].as_str().unwrap().to_string();
    assert_eq!(manifest_v2["current"], json!(v2_id));
    assert_eq!(manifest_v2["revisions"][1]["number"], json!(2));
    assert_eq!(manifest_v2["revisions"][1]["parent"], json!(v1_id));
    assert_eq!(manifest_v2["revisions"][1]["frames"], json!(45));

    // Replay through an independent MCP process with the same business
    // request_id returns the original v2 without adding a version.
    let replay_input = apply_edit_input(
        &project_id,
        "dropped-response-v2",
        json!(v1_id),
        json!([{"op": "remove_range", "start_frame": 20, "end_frame": 25}]),
        "none",
        true,
    );
    let replay = mcp_c
        .project_task(&folder, "apply_edit", Some(replay_input), false)
        .expect_ok("replay dropped response request")
        .0;
    assert_eq!(replay["commit"]["replayed"], json!(true));
    assert_eq!(replay["commit"]["revision_id"], json!(v2_id));
    assert_eq!(replay["commit"]["revision_number"], json!(2));
    assert_eq!(read_manifest(&data, &project_id)["revisions"].as_array().unwrap().len(), 2);

    // 2. Commit v3 via MCP, then SIGKILL the owner service.
    let v3_input = apply_edit_input(
        &project_id,
        "owner-sigkill-v3",
        json!(v2_id),
        json!([{"op": "remove_range", "start_frame": 25, "end_frame": 30}]),
        "none",
        true,
    );
    let v3_reply = mcp_c
        .project_task(&folder, "apply_edit", Some(v3_input.clone()), false)
        .expect_ok("commit v3 before sigkill")
        .0;
    assert_eq!(v3_reply["commit"]["replayed"], json!(false));
    assert_eq!(v3_reply["commit"]["revision_number"], json!(3));
    let v3_id = v3_reply["commit"]["revision_id"].as_str().unwrap().to_string();
    let manifest_v3 = wait_manifest_current(&data, &project_id, &v3_id);
    assert_eq!(manifest_v3["revisions"].as_array().unwrap().len(), 3);
    assert_eq!(manifest_v3["revisions"][2]["frames"], json!(40));
    assert_eq!(fs::read(&source).expect("source bytes"), source_bytes);

    let (status_c, stderr_c) = mcp_c.wait_exit(Duration::from_secs(10));
    assert!(status_c.success(), "mcp C exit: {stderr_c}");
    assert!(stderr_c.is_empty(), "mcp C stderr: {stderr_c}");
    let stderr = service.force_kill();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");

    // 3. With the owner gone the lock is released; an independent MCP runs
    // standalone, retries/commits new work (v4) and replays it locally.
    let mut mcp_d = McpClient::spawn(&data);
    mcp_d.initialize();
    let v4_input = apply_edit_input(
        &project_id,
        "post-crash-v4",
        json!(v3_id),
        json!([{"op": "remove_range", "start_frame": 30, "end_frame": 35}]),
        "none",
        true,
    );
    let v4_reply = mcp_d
        .project_task(&folder, "apply_edit", Some(v4_input.clone()), false)
        .expect_ok("standalone post-crash edit")
        .0;
    assert_eq!(v4_reply["commit"]["replayed"], json!(false));
    assert_eq!(v4_reply["commit"]["revision_number"], json!(4));
    let v4_id = v4_reply["commit"]["revision_id"].as_str().unwrap().to_string();
    let manifest_v4 = wait_manifest_current(&data, &project_id, &v4_id);
    assert_eq!(manifest_v4["revisions"].as_array().unwrap().len(), 4);
    assert_eq!(manifest_v4["revisions"][3]["frames"], json!(35));

    let replay_d = mcp_d
        .project_task(&folder, "apply_edit", Some(v4_input.clone()), false)
        .expect_ok("standalone replay v4")
        .0;
    assert_eq!(replay_d["commit"]["replayed"], json!(true));
    assert_eq!(replay_d["commit"]["revision_id"], json!(v4_id));
    assert_eq!(read_manifest(&data, &project_id)["revisions"].as_array().unwrap().len(), 4);
    let (status_d, stderr_d) = mcp_d.wait_exit(Duration::from_secs(10));
    assert!(status_d.success(), "mcp D exit: {stderr_d}");
    assert!(stderr_d.is_empty(), "mcp D stderr: {stderr_d}");

    // 4. Restart the owner service on the same data dir (reclaims stale
    // socket); independent MCP replays both the pre-kill and post-crash
    // request ids and gets the original revisions with current unchanged.
    let restarted = RealService::start(&data, &[]);
    let mut mcp_e = McpClient::spawn(&data);
    mcp_e.initialize();
    let replay_e = mcp_e
        .project_task(&folder, "apply_edit", Some(v3_input), false)
        .expect_ok("owner replay v3 after restart")
        .0;
    assert_eq!(replay_e["commit"]["replayed"], json!(true));
    assert_eq!(replay_e["commit"]["revision_id"], json!(v3_id));
    assert_eq!(replay_e["commit"]["revision_number"], json!(3));
    let replay_v4_owner = mcp_e
        .project_task(&folder, "apply_edit", Some(v4_input), false)
        .expect_ok("owner replay v4 after restart")
        .0;
    assert_eq!(replay_v4_owner["commit"]["replayed"], json!(true));
    assert_eq!(replay_v4_owner["commit"]["revision_id"], json!(v4_id));
    let manifest_after_replays = read_manifest(&data, &project_id);
    assert_eq!(manifest_after_replays["revisions"].as_array().unwrap().len(), 4);
    assert_eq!(manifest_after_replays["current"], json!(v4_id));

    // Reverse handoff: desktop HTTP and CLI both read the owner's v4 state.
    let (status, html_project, text) =
        http_json(restarted.port, "GET", &format!("/api/projects/{project_id}"), None);
    assert_eq!(status, 200, "desktop GET failed: {text}");
    assert_eq!(html_project["current"], json!(v4_id));
    let cli = parse_cli_success(
        &run_cli(&["project", "locate", &folder, "--data", data.to_str().unwrap()]),
        "CLI locate after restart",
    );
    assert_eq!(cli["project"]["current_revision"]["id"], json!(v4_id));
    assert_eq!(cli["project"]["version_count"], json!(4));

    let (status_e, stderr_e) = mcp_e.wait_exit(Duration::from_secs(10));
    assert!(status_e.success(), "mcp E exit: {stderr_e}");
    assert!(stderr_e.is_empty(), "mcp E stderr: {stderr_e}");
    let stderr = restarted.stop_graceful();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
    assert_eq!(fs::read(&source).expect("source bytes"), source_bytes);
}

fn real_ffprobe() -> String {
    let output = Command::new("sh")
        .args(["-c", "command -v ffprobe"])
        .output()
        .expect("locate ffprobe");
    assert!(output.status.success(), "ffprobe not found on PATH");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn write_blocking_ffprobe_wrapper(path: &Path, real: &str) {
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "-version" ]; then
  exec '{real}' "$@"
fi
if [ -f "$CUTLINE_TEST_FFPROBE_DIR/block" ]; then
  echo "$$" > "$CUTLINE_TEST_FFPROBE_DIR/ready-$$"
  while [ -f "$CUTLINE_TEST_FFPROBE_DIR/block" ]; do
    sleep 0.05
  done
fi
exec '{real}' "$@"
"#
    );
    fs::write(path, script).expect("write ffprobe wrapper");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod wrapper");
}

fn clear_ready_markers(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("ready-") {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

fn ready_pids(dir: &Path) -> Vec<u32> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("ready-") {
            if let Ok(text) = fs::read_to_string(entry.path())
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                pids.push(pid);
            }
        }
    }
    pids.sort_unstable();
    pids
}

fn wait_marker_pids(dir: &Path, count: usize, timeout: Duration) -> Vec<u32> {
    let deadline = Instant::now() + timeout;
    loop {
        let pids = ready_pids(dir);
        if pids.len() >= count {
            return pids;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {count} ffprobe marker(s); got {pids:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn run_cli_bounded(args: &[&str], timeout: Duration) -> (Option<i32>, String, String, bool) {
    let mut child = clean_command()
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn bounded cli");
    let started = Instant::now();
    let mut timed_out = false;
    loop {
        match child.try_wait().expect("poll bounded cli") {
            Some(_) => break,
            None if started.elapsed() >= timeout => {
                timed_out = true;
                let _ = child.kill();
                break;
            }
            None => thread::sleep(Duration::from_millis(10)),
        }
    }
    let output = child.wait_with_output().expect("collect bounded cli");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        timed_out,
    )
}

fn poll_job_terminal(client: &mut McpClient, job_id: &str, timeout: Duration) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        let status = client
            .tool_call("job_status", json!({"job_id": job_id}))
            .expect_ok("job_status poll")
            .0;
        if matches!(
            status["state"].as_str(),
            Some("completed" | "failed" | "cancelled")
        ) {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "job {job_id} did not reach terminal state: {status}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn pid_alive(pid: u32) -> bool {
    // A signal-zero probe works on macOS as well as Linux, without procfs.
    let pid = rustix::process::Pid::from_raw(pid.try_into().unwrap()).expect("child pid");
    match rustix::process::test_kill_process(pid) {
        Ok(()) => true,
        Err(rustix::io::Errno::SRCH) => false,
        Err(err) => panic!("cannot check child {pid:?}: {err}"),
    }
}

fn wait_pid_gone(pid: u32, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while pid_alive(pid) {
        assert!(Instant::now() < deadline, "pid {pid} did not exit before timeout");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn owner_cancel_propagates_to_running_job_protocol_notification_eof_and_queued() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    let workspace2 = temp.path().join("media2");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&workspace2).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let markers = temp.path().join("ffprobe-markers");
    fs::create_dir_all(&markers).unwrap();
    let wrapper = temp.path().join("ffprobe-wrapper.sh");
    write_blocking_ffprobe_wrapper(&wrapper, &real_ffprobe());
    let markers_text = markers.to_str().unwrap().to_string();
    let wrapper_text = wrapper.to_str().unwrap().to_string();
    let service = RealService::start(
        &data,
        &[
            ("FFPROBE", wrapper_text.as_str()),
            ("CUTLINE_TEST_FFPROBE_DIR", markers_text.as_str()),
        ],
    );

    let mut mcp = McpClient::spawn(&data);
    mcp.initialize();
    let fixture = create_v1_with_caption(&mut mcp, &workspace, &data, &source);
    let project_id = fixture.project_id.clone();
    let v1_id = fixture.v1_id.clone();
    let folder = fixture.folder.clone();

    let mut helper = McpClient::spawn(&data);
    helper.initialize();
    let fixture2 = create_v1_with_caption(&mut helper, &workspace2, &data, &source);
    let project2 = fixture2.project_id.clone();
    let v1_id2 = fixture2.v1_id.clone();
    let folder2 = fixture2.folder.clone();

    // --- A. running job cancelled by MCP job_cancel ---
    fs::copy(&source, workspace.join("clip2.mp4")).expect("copy clip2");
    let baseline_assets = read_manifest(&data, &project_id)["assets"].as_array().unwrap().len();
    let baseline_manifest = manifest_bytes(&data, &project_id);
    clear_ready_markers(&markers);
    fs::write(markers.join("block"), b"1").expect("write block");
    let submitted = mcp
        .project_task(
            &folder,
            "import",
            Some(json!({"kind": "video", "path": "clip2.mp4"})),
            true,
        )
        .expect_ok("submit blocking import job")
        .0;
    let job_id = submitted["job_id"].as_str().expect("job id").to_string();
    let pid = wait_marker_pids(&markers, 1, Duration::from_secs(15))[0];
    let (cancelled_reply, _) = mcp
        .tool_call("job_cancel", json!({"job_id": job_id}))
        .expect_ok("job_cancel blocking import");
    assert_eq!(cancelled_reply["state"], json!("cancelled"), "{cancelled_reply}");
    assert_eq!(cancelled_reply["result"], Value::Null);
    assert_eq!(cancelled_reply["error"], Value::Null);
    let finished_at = cancelled_reply["finished_at"].clone();
    assert!(finished_at.is_u64());
    wait_pid_gone(pid, Duration::from_secs(10));
    wait_until(Duration::from_secs(10), "cancelled import has no asset/turn side effect", || {
        let manifest = read_manifest(&data, &project_id);
        manifest["assets"].as_array().unwrap().len() == baseline_assets
            && manifest["revisions"].as_array().unwrap().len() == 1
    });
    let manifest_after_cancel = read_manifest(&data, &project_id);
    assert_eq!(manifest_after_cancel["assets"].as_array().unwrap().len(), baseline_assets);
    assert_eq!(manifest_after_cancel["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(manifest_after_cancel["current"], json!(v1_id));
    let _ = baseline_manifest;
    // Repeated cancel keeps the terminal state and finished_at.
    let repeated = mcp
        .tool_call("job_cancel", json!({"job_id": job_id}))
        .expect_ok("repeat job_cancel")
        .0;
    assert_eq!(repeated["state"], json!("cancelled"));
    assert_eq!(repeated["finished_at"], finished_at);

    // --- B. protocol notifications/cancelled propagates to owner ---
    fs::copy(&source, workspace.join("clip3.mp4")).expect("copy clip3");
    clear_ready_markers(&markers);
    let request_id = mcp.allocate_id();
    mcp.send_request(
        request_id,
        "tools/call",
        json!({
            "name": "project_task",
            "arguments": {
                "folder": folder,
                "action": "import",
                "input": {"kind": "video", "path": "clip3.mp4"}
            }
        }),
    );
    let pid = wait_marker_pids(&markers, 1, Duration::from_secs(15))[0];
    mcp.notify("notifications/cancelled", json!({"requestId": request_id}));
    wait_pid_gone(pid, Duration::from_secs(10));
    wait_until(Duration::from_secs(10), "protocol-cancelled import no side effect", || {
        let manifest = read_manifest(&data, &project_id);
        manifest["assets"].as_array().unwrap().len() == baseline_assets
            && manifest["revisions"].as_array().unwrap().len() == 1
    });
    let ping = mcp.rpc_call("ping", json!({}));
    assert!(ping.get("error").is_none(), "MCP must stay responsive after protocol cancel: {ping}");

    // --- C. stdin EOF cancels an active owner-routed request ---
    fs::copy(&source, workspace.join("clip4.mp4")).expect("copy clip4");
    clear_ready_markers(&markers);
    let mut eof_client = McpClient::spawn(&data);
    eof_client.initialize();
    let eof_request_id = eof_client.allocate_id();
    eof_client.send_request(
        eof_request_id,
        "tools/call",
        json!({
            "name": "project_task",
            "arguments": {
                "folder": folder,
                "action": "import",
                "input": {"kind": "video", "path": "clip4.mp4"}
            }
        }),
    );
    let pid = wait_marker_pids(&markers, 1, Duration::from_secs(15))[0];
    eof_client.close_stdin();
    wait_pid_gone(pid, Duration::from_secs(10));
    let (exit_status, exit_stderr) = eof_client.wait_exit(Duration::from_secs(15));
    assert!(exit_status.success(), "EOF MCP exit: {exit_stderr}");
    assert!(exit_stderr.is_empty(), "EOF MCP stderr: {exit_stderr}");
    wait_until(Duration::from_secs(10), "EOF-cancelled import no side effect", || {
        let manifest = read_manifest(&data, &project_id);
        manifest["assets"].as_array().unwrap().len() == baseline_assets
            && manifest["revisions"].as_array().unwrap().len() == 1
    });

    // --- D. queued owner request cancelled via transport request.cancel ---
    // Both owner workers are occupied by blocking imports on two projects; a
    // third tool.call is queued in the owner gateway and cancelled before it
    // may execute. Retrying cancel_request until it reports true proves the
    // request reached the gateway queue (no fixed sleep guess).
    fs::copy(&source, workspace.join("block-a.mp4")).expect("copy block-a");
    fs::copy(&source, workspace2.join("block-b.mp4")).expect("copy block-b");
    clear_ready_markers(&markers);
    let mut client_g = McpClient::spawn(&data);
    client_g.initialize();
    let mut client_h = McpClient::spawn(&data);
    client_h.initialize();
    let id_g = client_g.allocate_id();
    client_g.send_request(
        id_g,
        "tools/call",
        json!({
            "name": "project_task",
            "arguments": {
                "folder": folder,
                "action": "import",
                "input": {"kind": "video", "path": "block-a.mp4"}
            }
        }),
    );
    let id_h = client_h.allocate_id();
    client_h.send_request(
        id_h,
        "tools/call",
        json!({
            "name": "project_task",
            "arguments": {
                "folder": folder2,
                "action": "import",
                "input": {"kind": "video", "path": "block-b.mp4"}
            }
        }),
    );
    let blocker_pids = wait_marker_pids(&markers, 2, Duration::from_secs(15));
    let pid_a = blocker_pids[0];
    let pid_b = blocker_pids[1];
    let manifest1_before_queued = read_manifest(&data, &project_id);
    let queued_input = apply_edit_input(
        &project_id,
        "queued-cancel-edit",
        json!(v1_id),
        json!([{"op": "remove_range", "start_frame": 10, "end_frame": 12}]),
        "none",
        true,
    );
    let queued_call = ToolCall::ProjectTask {
        folder: folder.clone(),
        action: ProjectTaskAction::Edit { input: queued_input.clone() },
        job: false,
    };
    begin_owner_request(&data, "queued-owner-request");
    let queued_rx = spawn_owner_tool_call(&data, "queued-owner-request", queued_call);
    assert!(
        wait_owner_cancel_seen(&data, "queued-owner-request", Duration::from_secs(10)),
        "queued owner request never reached the gateway registry"
    );
    // Queued cancel must settle immediately while both workers remain blocked.
    let settle_started = Instant::now();
    let queued_outcome = queued_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("queued cancel must settle without waiting for workers");
    assert_eq!(queued_outcome, "cancelled");
    assert!(settle_started.elapsed() < Duration::from_secs(2));
    // A second queued request also settles immediately; repeated cancel is safe.
    let mut queued_input_2 = queued_input;
    if let Some(object) = queued_input_2.as_object_mut() {
        object.insert("request_id".into(), json!("queued-owner-request-2"));
    }
    let queued_call_2 = ToolCall::ProjectTask {
        folder: folder.clone(),
        action: ProjectTaskAction::Edit { input: queued_input_2 },
        job: false,
    };
    begin_owner_request(&data, "queued-owner-request-2");
    let queued_rx_2 = spawn_owner_tool_call(&data, "queued-owner-request-2", queued_call_2);
    assert!(
        wait_owner_cancel_seen(&data, "queued-owner-request-2", Duration::from_secs(10)),
        "second queued owner request never reached the gateway registry"
    );
    let _repeat = OwnerClient::connect(&data)
        .and_then(|mut client| {
            client.set_timeout(Duration::from_secs(2))?;
            client.cancel_request("queued-owner-request-2")
        })
        .expect("repeat cancel rpc");
    let queued_outcome_2 = queued_rx_2
        .recv_timeout(Duration::from_secs(2))
        .expect("second queued cancel must settle immediately");
    assert_eq!(queued_outcome_2, "cancelled");
    // Both blockers are still held, so neither queued edit executed.
    assert!(pid_alive(pid_a));
    assert!(pid_alive(pid_b));
    assert_eq!(read_manifest(&data, &project_id)["revisions"].as_array().unwrap().len(), 1);
    // Release blockers: no late execution of cancelled queued requests.
    fs::remove_file(markers.join("block")).expect("remove block");
    let g_reply = client_g.recv_for_id(id_g, Duration::from_secs(30));
    let h_reply = client_h.recv_for_id(id_h, Duration::from_secs(30));
    assert!(McpClient::tool_call_value(g_reply).expect_ok("blocker import A").0["ok"] == true);
    assert!(McpClient::tool_call_value(h_reply).expect_ok("blocker import B").0["ok"] == true);
    let manifest1_after = read_manifest(&data, &project_id);
    let manifest2_after = read_manifest(&data, &project2);
    assert_eq!(
        manifest1_after["revisions"].as_array().unwrap().len(),
        manifest1_before_queued["revisions"].as_array().unwrap().len()
    );
    assert_eq!(manifest1_after["current"], manifest1_before_queued["current"]);
    assert_eq!(manifest2_after["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(manifest2_after["current"], json!(v1_id2));

    // Service and owner remain usable after all cancellations.
    let mut owner = OwnerClient::connect(&data).expect("owner still alive");
    assert_eq!(owner.ping().expect("ping after cancellations").service_pid, service.pid());
    let _ = (client_g.wait_exit(Duration::from_secs(10)), client_h.wait_exit(Duration::from_secs(10)));
    let (status, stderr) = mcp.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "mcp exit: {stderr}");
    assert!(stderr.is_empty(), "mcp stderr: {stderr}");
    let (status2, stderr2) = helper.wait_exit(Duration::from_secs(10));
    assert!(status2.success(), "helper mcp exit: {stderr2}");
    assert!(stderr2.is_empty(), "helper mcp stderr: {stderr2}");
    let stderr = service.stop_graceful();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
}

fn spawn_owner_tool_call(
    data: &Path,
    request_id: &str,
    call: ToolCall,
) -> mpsc::Receiver<String> {
    let data = data.to_path_buf();
    let request_id = request_id.to_string();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let result = OwnerClient::connect(&data).and_then(|mut client| {
            client.set_timeout(Duration::from_secs(60))?;
            client.tool_call(&request_id, &call)
        });
        let outcome = match result {
            Ok(OwnerToolResult::Value(_)) => "ok".to_string(),
            Ok(OwnerToolResult::Error(error)) => error.code.to_string(),
            Err(error) => error.code().to_string(),
        };
        let _ = tx.send(outcome);
    });
    rx
}

fn begin_owner_request(data: &Path, request_id: &str) {
    let mut client = OwnerClient::connect(data).expect("connect begin request");
    client
        .begin_request(request_id)
        .expect("owner request begin");
}

fn wait_owner_cancel_seen(data: &Path, request_id: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(mut client) = OwnerClient::connect(data)
            && client.set_timeout(Duration::from_secs(2)).is_ok()
            && client.cancel_request(request_id).unwrap_or(false)
        {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    false
}

fn send_project_task(
    client: &mut McpClient,
    rpc_id: u64,
    folder: &str,
    action: &str,
    input: Value,
) {
    client.send_request(
        rpc_id,
        "tools/call",
        json!({
            "name": "project_task",
            "arguments": {
                "folder": folder,
                "action": action,
                "input": input
            }
        }),
    );
}

#[test]
fn owner_concurrent_same_and_different_request_ids_commit_once() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace1 = temp.path().join("media1");
    let workspace2 = temp.path().join("media2");
    fs::create_dir_all(&workspace1).unwrap();
    fs::create_dir_all(&workspace2).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let service = RealService::start(&data, &[]);

    let mut mcp_a = McpClient::spawn(&data);
    mcp_a.initialize();
    let fixture1 = create_v1_with_caption(&mut mcp_a, &workspace1, &data, &source);
    let mut mcp_b = McpClient::spawn(&data);
    mcp_b.initialize();

    // Concurrent same request_id + same content: both calls succeed with the
    // same revision, exactly one newly committed and one replayed.
    let same_input = apply_edit_input(
        &fixture1.project_id,
        "conc-same-id",
        json!(fixture1.v1_id),
        json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
        "none",
        true,
    );
    let id_a = mcp_a.allocate_id();
    let id_b = mcp_b.allocate_id();
    send_project_task(&mut mcp_a, id_a, &fixture1.folder, "apply_edit", same_input.clone());
    send_project_task(&mut mcp_b, id_b, &fixture1.folder, "apply_edit", same_input);
    let reply_a = McpClient::tool_call_value(mcp_a.recv_for_id(id_a, Duration::from_secs(40)));
    let reply_b = McpClient::tool_call_value(mcp_b.recv_for_id(id_b, Duration::from_secs(40)));
    let (payload_a, _) = reply_a.expect_ok("concurrent same id A");
    let (payload_b, _) = reply_b.expect_ok("concurrent same id B");
    let v2_a = payload_a["commit"]["revision_id"].as_str().expect("A revision");
    let v2_b = payload_b["commit"]["revision_id"].as_str().expect("B revision");
    assert_eq!(v2_a, v2_b, "concurrent same request_id must resolve to one revision");
    assert_eq!(payload_a["commit"]["revision_number"], json!(2));
    assert_eq!(payload_b["commit"]["revision_number"], json!(2));
    let replayed_a = payload_a["commit"]["replayed"].as_bool().unwrap();
    let replayed_b = payload_b["commit"]["replayed"].as_bool().unwrap();
    assert_ne!(replayed_a, replayed_b, "exactly one call must be a fresh commit");
    let manifest1 = read_manifest(&data, &fixture1.project_id);
    assert_eq!(manifest1["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(manifest1["current"], json!(v2_a));
    assert_eq!(manifest1["revisions"][1]["parent"], json!(fixture1.v1_id));

    // Concurrent different request_ids on the same parent: only one commits.
    let fixture2 = create_v1_with_caption(&mut mcp_a, &workspace2, &data, &source);
    let input_a = apply_edit_input(
        &fixture2.project_id,
        "conc-diff-a",
        json!(fixture2.v1_id),
        json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
        "none",
        true,
    );
    let input_b = apply_edit_input(
        &fixture2.project_id,
        "conc-diff-b",
        json!(fixture2.v1_id),
        json!([{"op": "remove_range", "start_frame": 20, "end_frame": 25}]),
        "none",
        true,
    );
    let id_a = mcp_a.allocate_id();
    let id_b = mcp_b.allocate_id();
    send_project_task(&mut mcp_a, id_a, &fixture2.folder, "apply_edit", input_a);
    send_project_task(&mut mcp_b, id_b, &fixture2.folder, "apply_edit", input_b);
    let reply_a = McpClient::tool_call_value(mcp_a.recv_for_id(id_a, Duration::from_secs(40)));
    let reply_b = McpClient::tool_call_value(mcp_b.recv_for_id(id_b, Duration::from_secs(40)));
    let mut successes = Vec::new();
    let mut failures = Vec::new();
    for (label, reply) in [("A", reply_a), ("B", reply_b)] {
        match reply {
            Reply::Tool { is_error: false, payload, .. } if payload["ok"] == json!(true) => {
                successes.push(payload);
            }
            Reply::Tool { is_error: true, payload, .. } => {
                let code = payload["error"]["code"].as_str().unwrap_or("").to_string();
                assert!(
                    matches!(code.as_str(), "parent_conflict" | "workspace_busy" | "request_conflict"),
                    "{label}: unexpected concurrent failure {code:?}: {payload}"
                );
                failures.push(code);
            }
            other => panic!("{label}: unexpected concurrent reply {other:?}"),
        }
    }
    assert_eq!(successes.len(), 1, "exactly one different-id commit must succeed; successes={successes:?} failures={failures:?}");
    assert_eq!(failures.len(), 1);
    let winner = &successes[0];
    let winner_id = winner["commit"]["revision_id"].as_str().expect("winner revision").to_string();
    assert_eq!(winner["commit"]["revision_number"], json!(2));
    assert_eq!(winner["commit"]["replayed"], json!(false));
    let manifest2 = read_manifest(&data, &fixture2.project_id);
    assert_eq!(manifest2["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(manifest2["current"], json!(winner_id));
    assert_eq!(manifest2["revisions"][1]["parent"], json!(fixture2.v1_id));
    assert_eq!(manifest2["revisions"][1]["id"], json!(winner_id));

    let (status_a, stderr_a) = mcp_a.wait_exit(Duration::from_secs(10));
    assert!(status_a.success(), "mcp A exit: {stderr_a}");
    assert!(stderr_a.is_empty(), "mcp A stderr: {stderr_a}");
    let (status_b, stderr_b) = mcp_b.wait_exit(Duration::from_secs(10));
    assert!(status_b.success(), "mcp B exit: {stderr_b}");
    assert!(stderr_b.is_empty(), "mcp B stderr: {stderr_b}");
    let stderr = service.stop_graceful();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
}

fn expect_raw_owner_error(response: &Value, expected_code: &str) {
    assert_eq!(response["ok"], json!(false), "expected error response: {response}");
    assert_eq!(response["error"]["code"], json!(expected_code), "unexpected error: {response}");
}

fn wait_raw_error(response: &Value, expected_code: &str) {
    expect_raw_owner_error(response, expected_code);
    assert!(
        response["error"]["message"].as_str().is_some_and(|message| !message.is_empty()),
        "missing error message: {response}"
    );
}

#[test]
fn owner_protocol_security_identity_auth_boundaries_reject_without_writes() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let source_bytes = fs::read(&source).expect("source bytes");
    let data = temp.path().join("data");
    let service = RealService::start(&data, &[]);
    let mut mcp = McpClient::spawn(&data);
    mcp.initialize();
    let fixture = create_v1_with_caption(&mut mcp, &workspace, &data, &source);
    let project_id = fixture.project_id.clone();
    let v1_id = fixture.v1_id.clone();
    let folder = fixture.folder.clone();
    let canonical_data = fs::canonicalize(&data).expect("canonical data");
    let data_text = canonical_data.to_str().unwrap().to_string();
    let other_data = temp.path().join("other-data");
    fs::create_dir_all(&other_data).unwrap();
    let other_data_text = fs::canonicalize(&other_data).unwrap().to_str().unwrap().to_string();

    let manifest_before = manifest_bytes(&data, &project_id);
    let workspace_before = snapshot_tree(&workspace);
    let project_dir = data.join("projects").join(&project_id);
    let project_entries_before = snapshot_tree(&project_dir);

    let valid_edit_input = apply_edit_input(
        &project_id,
        "raw-boundary-edit",
        json!(v1_id),
        json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
        "none",
        true,
    );
    let valid_call = ToolCall::ProjectTask {
        folder: folder.clone(),
        action: ProjectTaskAction::Edit { input: valid_edit_input },
        job: false,
    };

    // Wrong protocol version, wrong data dir, missing fields and unknown
    // methods/call shapes are rejected before any operation executes.
    let wrong_version = json!({
        "id": 1,
        "method": OWNER_METHOD_TOOL_CALL,
        "params": {
            "protocol_version": 999,
            "data_dir": data_text,
            "request_id": "raw-wrong-version",
            "call": serde_json::to_value(&valid_call).unwrap(),
        }
    });
    wait_raw_error(&raw_owner_request(&service.endpoint, &wrong_version), "protocol_version_mismatch");

    let wrong_data = json!({
        "id": 2,
        "method": OWNER_METHOD_TOOL_CALL,
        "params": {
            "protocol_version": OWNER_PROTOCOL_VERSION,
            "data_dir": other_data_text,
            "request_id": "raw-wrong-data",
            "call": serde_json::to_value(&valid_call).unwrap(),
        }
    });
    wait_raw_error(&raw_owner_request(&service.endpoint, &wrong_data), "data_dir_mismatch");

    let missing_version = json!({
        "id": 3,
        "method": OWNER_METHOD_TOOL_CALL,
        "params": {
            "data_dir": data_text,
            "request_id": "raw-missing-version",
            "call": serde_json::to_value(&valid_call).unwrap(),
        }
    });
    wait_raw_error(&raw_owner_request(&service.endpoint, &missing_version), "invalid_arguments");

    let missing_data = json!({
        "id": 4,
        "method": OWNER_METHOD_TOOL_CALL,
        "params": {
            "protocol_version": OWNER_PROTOCOL_VERSION,
            "request_id": "raw-missing-data",
            "call": serde_json::to_value(&valid_call).unwrap(),
        }
    });
    wait_raw_error(&raw_owner_request(&service.endpoint, &missing_data), "invalid_arguments");

    let unknown_method = json!({
        "id": 5,
        "method": "shell.exec",
        "params": {
            "protocol_version": OWNER_PROTOCOL_VERSION,
            "data_dir": data_text,
            "command": "touch /tmp/should-not-exist",
        }
    });
    wait_raw_error(&raw_owner_request(&service.endpoint, &unknown_method), "unknown_method");

    let unknown_call = json!({
        "id": 6,
        "method": OWNER_METHOD_TOOL_CALL,
        "params": {
            "protocol_version": OWNER_PROTOCOL_VERSION,
            "data_dir": data_text,
            "request_id": "raw-unknown-call",
            "call": {"call": "shell_exec", "command": "id"},
        }
    });
    wait_raw_error(&raw_owner_request(&service.endpoint, &unknown_call), "invalid_arguments");

    let unknown_cancel = json!({
        "id": 7,
        "method": OWNER_METHOD_REQUEST_CANCEL,
        "params": {
            "protocol_version": OWNER_PROTOCOL_VERSION,
            "data_dir": data_text,
            "request_id": "no-such-request",
        }
    });
    let cancel_reply = raw_owner_request(&service.endpoint, &unknown_cancel);
    assert_eq!(cancel_reply["ok"], json!(true), "{cancel_reply}");
    assert_eq!(cancel_reply["result"]["cancelled"], json!(false));

    // Restricted owner operations cannot open the data directory as a workspace.
    let inside_data_call = ToolCall::ProjectOpen { folder: data_text.clone() };
    let restricted = json!({
        "id": 8,
        "method": OWNER_METHOD_TOOL_CALL,
        "params": {
            "protocol_version": OWNER_PROTOCOL_VERSION,
            "data_dir": data_text,
            "request_id": "raw-restricted-open",
            "call": serde_json::to_value(&inside_data_call).unwrap(),
        }
    });
    let restricted_reply = raw_owner_request(&service.endpoint, &restricted);
    assert_eq!(restricted_reply["ok"], json!(true), "{restricted_reply}");
    assert_eq!(restricted_reply["result"]["status"], json!("error"));
    assert_eq!(
        restricted_reply["result"]["error"]["code"],
        json!("unauthorized_directory"),
        "{restricted_reply}"
    );

    // Owner router mapped the rejection to the existing structured error and
    // left manifest/workspace/project tree byte-identical.
    assert_eq!(manifest_bytes(&data, &project_id), manifest_before);
    assert_eq!(snapshot_tree(&workspace), workspace_before);
    assert_eq!(snapshot_tree(&project_dir), project_entries_before);
    assert_eq!(read_manifest(&data, &project_id)["revisions"].as_array().unwrap().len(), 1);

    // MCP cannot borrow internal Pi tool names or pass token/unknown fields.
    let internal_attempt = mcp.tool_call("internal_tool", json!({"tool": "view_frames"}));
    match internal_attempt {
        Reply::Rpc { code, .. } => assert_eq!(code, -32602),
        other => panic!("internal_tool must be rejected by MCP schema: {other:?}"),
    }
    let mut forged_input = apply_edit_input(
        &project_id,
        "forged-field-edit",
        json!(v1_id),
        json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
        "none",
        true,
    );
    forged_input["internal_token"] = json!("forged-token");
    let forged = mcp.project_task(&folder, "apply_edit", Some(forged_input), false);
    match forged {
        Reply::Rpc { code, .. } => assert_eq!(code, -32602),
        other => panic!("unknown apply_edit field must be -32602: {other:?}"),
    }
    // Importing a file outside the workspace stays unauthorized through owner.
    let outside = temp.path().join("outside.mp4");
    fs::copy(&source, &outside).expect("copy outside");
    let import_outside = mcp
        .project_task(
            &folder,
            "import",
            Some(json!({"kind": "video", "path": outside.to_str().unwrap()})),
            false,
        )
        .expect_error(&["unauthorized_path"], "outside workspace import");
    assert_eq!(import_outside.0["error"]["code"], json!("unauthorized_path"));
    assert_eq!(fs::read(&outside).expect("outside bytes"), source_bytes);
    assert_eq!(manifest_bytes(&data, &project_id), manifest_before);
    assert_eq!(snapshot_tree(&workspace), workspace_before);

    // HTTP internal Pi tool requires the real active-turn token; forged or
    // missing tokens are 403 and do not modify project state.
    let internal_path = format!("/api/projects/{project_id}/internal/tool");
    let internal_body = json!({"tool": "view_frames", "arguments": {}});
    let (status, no_token_body) = http_request(service.port, "POST", &internal_path, Some(&internal_body));
    assert_eq!(status, 403, "internal tool without token must be 403: {no_token_body}");
    let (status, forged_body) = http_request_headers(
        service.port,
        "POST",
        &internal_path,
        Some(&internal_body),
        &[("x-cutline-internal-token", "forged-token")],
    );
    assert_eq!(status, 403, "internal tool with forged token must be 403: {forged_body}");
    assert!(!forged_body.contains("forged-token"));
    assert_eq!(manifest_bytes(&data, &project_id), manifest_before);

    // Unsafe endpoint directory (not private 0700) rejects owner routing
    // without touching the workspace/manifest or scraping the lock.
    let unsafe_workspace = temp.path().join("unsafe-media");
    fs::create_dir_all(&unsafe_workspace).unwrap();
    let unsafe_data = temp.path().join("unsafe-data");
    let mut mcp_unsafe = McpClient::spawn(&unsafe_data);
    mcp_unsafe.initialize();
    let unsafe_fixture =
        create_v1_with_caption(&mut mcp_unsafe, &unsafe_workspace, &unsafe_data, &source);
    let unsafe_manifest_before = manifest_bytes(&unsafe_data, &unsafe_fixture.project_id);
    let unsafe_tree_before = snapshot_tree(&unsafe_workspace);
    let held_store = cutline::store::Store::open(&unsafe_data).expect("hold store lock");
    let channel_dir = cutline::session::transport::owner::owner_channel_dir(&unsafe_data)
        .expect("unsafe channel dir");
    fs::create_dir_all(&channel_dir).unwrap();
    fs::set_permissions(&channel_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let started = Instant::now();
    let unsafe_input = apply_edit_input(
        &unsafe_fixture.project_id,
        "unsafe-endpoint-edit",
        json!(unsafe_fixture.v1_id),
        json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
        "none",
        true,
    );
    let unsafe_error = mcp_unsafe
        .project_task(
            &unsafe_fixture.folder,
            "apply_edit",
            Some(unsafe_input),
            false,
        )
        .expect_error(&["endpoint_unsafe"], "unsafe endpoint routing")
        .0;
    assert_eq!(unsafe_error["error"]["code"], json!("endpoint_unsafe"));
    assert!(started.elapsed() < Duration::from_secs(5), "unsafe endpoint rejection must be bounded");
    assert_eq!(manifest_bytes(&unsafe_data, &unsafe_fixture.project_id), unsafe_manifest_before);
    assert_eq!(snapshot_tree(&unsafe_workspace), unsafe_tree_before);
    drop(held_store);

    // Spoofed owner identity (valid socket/dir but ping reports another data
    // dir) is rejected as owner_identity_mismatch with zero writes.
    let spoof_workspace = temp.path().join("spoof-media");
    fs::create_dir_all(&spoof_workspace).unwrap();
    let spoof_data = temp.path().join("spoof-data");
    let mut mcp_spoof = McpClient::spawn(&spoof_data);
    mcp_spoof.initialize();
    let spoof_fixture =
        create_v1_with_caption(&mut mcp_spoof, &spoof_workspace, &spoof_data, &source);
    let spoof_manifest_before = manifest_bytes(&spoof_data, &spoof_fixture.project_id);
    let spoof_tree_before = snapshot_tree(&spoof_workspace);
    let spoof_store = cutline::store::Store::open(&spoof_data).expect("hold spoof store lock");
    let spoof_channel = cutline::session::transport::owner::owner_channel_dir(&spoof_data)
        .expect("spoof channel dir");
    fs::create_dir_all(&spoof_channel).unwrap();
    fs::set_permissions(&spoof_channel, fs::Permissions::from_mode(0o700)).unwrap();
    let spoof_socket = spoof_channel.join("cutline.sock");
    let spoof_listener = UnixListener::bind(&spoof_socket).unwrap();
    fs::set_permissions(&spoof_socket, fs::Permissions::from_mode(0o600)).unwrap();
    spoof_listener.set_nonblocking(true).unwrap();
    let stop_spoof = Arc::new(AtomicBool::new(false));
    let stop_for_thread = stop_spoof.clone();
    let spoof_pid = std::process::id();
    let spoof_other = other_data_text.clone();
    let spoof_thread = thread::spawn(move || {
        while !stop_for_thread.load(Ordering::SeqCst) {
            match accept_blocking_stream(&spoof_listener) {
                Ok(mut stream) => {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_ok() {
                        let request: Value =
                            serde_json::from_str(line.trim_end()).unwrap_or(Value::Null);
                        let response = json!({
                            "id": request["id"],
                            "ok": true,
                            "result": {
                                "protocol_version": OWNER_PROTOCOL_VERSION,
                                "service_pid": spoof_pid,
                                "instance_id": "spoofed-instance",
                                "data_dir": spoof_other,
                                "read_only": true,
                            }
                        });
                        let _ = stream.write_all(format!("{response}\n").as_bytes());
                        let _ = stream.flush();
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
    let spoof_input = apply_edit_input(
        &spoof_fixture.project_id,
        "spoof-identity-edit",
        json!(spoof_fixture.v1_id),
        json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
        "none",
        true,
    );
    let spoof_error = mcp_spoof
        .project_task(&spoof_fixture.folder, "apply_edit", Some(spoof_input), false)
        .expect_error(&["owner_identity_mismatch"], "spoofed owner identity")
        .0;
    assert_eq!(spoof_error["error"]["code"], json!("owner_identity_mismatch"));
    assert_eq!(manifest_bytes(&spoof_data, &spoof_fixture.project_id), spoof_manifest_before);
    assert_eq!(snapshot_tree(&spoof_workspace), spoof_tree_before);
    stop_spoof.store(true, Ordering::SeqCst);
    spoof_thread.join().expect("join spoof thread");
    drop(spoof_store);

    // Real service remains healthy after all rejections.
    let mut owner = OwnerClient::connect(&data).expect("owner still alive");
    assert_eq!(owner.ping().expect("final ping").service_pid, service.pid());

    let _ = mcp_unsafe.wait_exit(Duration::from_secs(10));
    let _ = mcp_spoof.wait_exit(Duration::from_secs(10));
    let (status, stderr) = mcp.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "mcp exit: {stderr}");
    assert!(stderr.is_empty(), "mcp stderr: {stderr}");
    let stderr = service.stop_graceful();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
}

fn make_in_process_app(data: &Path) -> Arc<App> {
    let store = Store::open(data).expect("open store for in-process owner");
    let provider = Provider::from_env().expect("provider");
    Arc::new(App {
        store,
        engines: Engines::from_env(),
        health: EngineStatus { filmcraft: false, ffmpeg: true, ffprobe: true },
        provider: tokio::sync::RwLock::new(provider),
        pi: None,
    })
}

#[test]
fn owner_channel_carries_images_or_returns_structured_overflow_and_retrieval() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");

    // Part A: real service returns a proof image through the trusted owner
    // channel for a normal apply_edit(proof="changed") (or a structured
    // images_omitted+retrieval recipe if it cannot fit).
    let service = RealService::start(&data, &[]);
    let mut mcp = McpClient::spawn(&data);
    mcp.initialize();
    let fixture = create_v1_with_caption(&mut mcp, &workspace, &data, &source);
    let project_id = fixture.project_id.clone();
    let v1_id = fixture.v1_id.clone();
    let proof_input = apply_edit_input(
        &project_id,
        "capacity-proof-image",
        json!(v1_id),
        json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
        "changed",
        false,
    );
    let (proof_payload, proof_content) = mcp
        .project_task(&fixture.folder, "apply_edit", Some(proof_input), false)
        .expect_ok("apply_edit with proof image over owner");
    assert_eq!(proof_payload["commit"]["committed"], json!(true));
    assert_eq!(proof_payload["commit"]["revision_number"], json!(2));
    let image_blocks = proof_content
        .iter()
        .filter(|block| block["type"].as_str() == Some("image"))
        .count();
    if image_blocks > 0 {
        assert!(image_blocks >= 1);
        let image = proof_content
            .iter()
            .find(|block| block["type"].as_str() == Some("image"))
            .unwrap();
        assert_eq!(image["mimeType"], json!("image/jpeg"));
        assert!(image["data"].as_str().is_some_and(|data| !data.is_empty()));
    } else {
        assert_eq!(proof_payload["images_omitted"], json!(true));
        assert_eq!(proof_payload["retrieval"]["tool"], json!("project_task"));
        assert_eq!(proof_payload["retrieval"]["action"], json!("view_frames"));
    }

    // Async job proof over the real owner: the job layer strips images but
    // retrieval still carries the exact compact `Proof frames:` list.
    let v2_id = proof_payload["commit"]["revision_id"].as_str().unwrap().to_string();
    let job_input = apply_edit_input(
        &project_id,
        "capacity-proof-job",
        json!(v2_id),
        json!([{"op": "remove_range", "start_frame": 20, "end_frame": 25}]),
        "changed",
        true,
    );
    let submitted = mcp
        .project_task(&fixture.folder, "apply_edit", Some(job_input), true)
        .expect_ok("submit proof job over owner")
        .0;
    let job_id = submitted["job_id"].as_str().expect("proof job id").to_string();
    let job_status = poll_job_terminal(&mut mcp, &job_id, Duration::from_secs(30));
    assert_eq!(job_status["state"], json!("completed"), "{job_status}");
    let envelope = &job_status["result"];
    assert_eq!(envelope["commit"]["committed"], json!(true), "{envelope}");
    let v3_id = envelope["commit"]["revision_id"].as_str().unwrap().to_string();
    assert_ne!(v3_id, v2_id);
    assert_eq!(envelope["images_omitted"], json!(true), "{envelope}");
    assert_eq!(envelope["images_omitted_reason"], json!("job_result_images_omitted"));
    let compact_text = envelope["result"].as_str().expect("compact job proof result");
    let proof_line = compact_text
        .lines()
        .find_map(|line| line.trim().strip_prefix("Proof frames:"))
        .expect("Proof frames line in job result");
    let proof_frames: Value = serde_json::from_str(proof_line.trim()).expect("job frames json");
    assert_eq!(envelope["retrieval"]["input"]["frames"], proof_frames, "{envelope}");
    assert_eq!(envelope["retrieval"]["input"]["id"], json!(v3_id), "{envelope}");
    assert!(
        envelope.get("retrieval_request").is_none(),
        "job envelope leaked internal marker: {envelope}"
    );

    let (status, stderr) = mcp.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "mcp exit: {stderr}");
    assert!(stderr.is_empty(), "mcp stderr: {stderr}");
    let stderr = service.stop_graceful();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");

    // Part B: deterministic small owner response budget (in-process
    // OwnerServer): image-bearing result is stripped to the compact
    // envelope+images_omitted+retrieval within the channel cap; oversized
    // text result returns a retryable structured result_too_large.
    let workspace2 = temp.path().join("media-small-budget");
    fs::create_dir_all(&workspace2).unwrap();
    let data2 = temp.path().join("data-small-budget");
    let mut setup = McpClient::spawn(&data2);
    setup.initialize();
    let fixture2 = create_v1_with_caption(&mut setup, &workspace2, &data2, &source);
    let (setup_status, setup_stderr) = setup.wait_exit(Duration::from_secs(10));
    assert!(setup_status.success(), "{setup_stderr}");

    let app = make_in_process_app(&data2);
    let config = OwnerConfig {
        transport: TransportConfig {
            max_request_bytes: 4 * 1024 * 1024,
            max_response_bytes: 2048,
        },
        request_timeout: Duration::from_secs(4),
        operation_timeout: Duration::from_secs(30),
        ..OwnerConfig::default()
    };
    let server = OwnerServer::start_with_config(app.clone(), config).expect("start bounded owner");
    let mut client = OwnerClient::connect(&data2).expect("connect bounded owner");
    client.set_timeout(Duration::from_secs(10)).expect("bounded timeout");

    let view_call = ToolCall::ProjectTask {
        folder: fixture2.folder.clone(),
        action: ProjectTaskAction::ViewFrames {
            target: Some(TaskSampleTarget::Timeline),
            id: Some(fixture2.v1_id.clone()),
            frames: Some(vec![0]),
            start_frame: None,
            end_frame: None,
            count: None,
            cols: None,
            compact: false,
        },
        job: false,
    };
    match client
        .tool_call("budget-view-frames", &view_call)
        .expect("tool.call view_frames")
    {
        OwnerToolResult::Value(value) => {
            assert_eq!(value["images_omitted"], json!(true), "{value}");
            assert_eq!(value["images_omitted_reason"], json!("output_too_large"));
            assert!(value["images_omitted_count"].as_u64().unwrap_or(0) >= 1);
            assert_eq!(value["retrieval"]["tool"], json!("project_task"));
            assert_eq!(value["retrieval"]["action"], json!("view_frames"));
            assert_eq!(value["retrieval"]["input"]["id"], json!(fixture2.v1_id));
            assert_eq!(value["retrieval"]["input"]["frames"], json!([0]));
            assert_eq!(value["ok"], json!(true));
            assert_eq!(value["project"]["id"], json!(fixture2.project_id));
            assert!(value.get("__cutline_mcp_content").is_none());
        }
        OwnerToolResult::Error(error) => {
            panic!("view_frames with image should stay recoverable via omission: {error:?}");
        }
    }

    // Large text result (non-compact inspect) exceeds the small budget and
    // yields a retryable structured error, never an oversized response.
    let inspect_call = ToolCall::InspectProject {
        folder: fixture2.folder.clone(),
        compact: false,
        detail: None,
        project_id: Some(Uuid::parse_str(&fixture2.project_id).expect("project uuid")),
    };
    match client
        .tool_call("budget-inspect-overflow", &inspect_call)
        .expect("tool.call inspect")
    {
        OwnerToolResult::Error(error) => {
            assert_eq!(error.code, "result_too_large", "{error:?}");
            assert_eq!(error.retryable, Some(true), "{error:?}");
            let details = error.details.expect("overflow details");
            assert_eq!(details["reason"], json!("owner_channel_limit"));
            assert_eq!(details["suggestion"], json!("compact=true"));
        }
        OwnerToolResult::Value(value) => {
            panic!("oversized non-compact inspect unexpectedly fit 2048 bytes: {value}");
        }
    }
    // The same connection/owner remains usable for another bounded request.
    let ping = client.ping().expect("ping after overflow");
    assert_eq!(ping.service_pid, std::process::id());
    server.shutdown_and_join().expect("shutdown bounded owner");
    drop(app);
}

#[test]
fn standalone_mcp_and_cli_keep_old_behavior_and_start_order_is_bounded() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let owner_dir = data.join("owner");

    // No service: standalone MCP works and creates no owner endpoint directory.
    let mut mcp = McpClient::spawn(&data);
    mcp.initialize();
    let fixture = create_v1_with_caption(&mut mcp, &workspace, &data, &source);
    assert!(!owner_dir.exists(), "standalone MCP must not create owner endpoint dir");
    let cli_locate = parse_cli_success(
        &run_cli(&["project", "locate", &fixture.folder, "--data", data.to_str().unwrap()]),
        "standalone CLI locate",
    );
    assert_eq!(cli_locate["project"]["id"], json!(fixture.project_id));
    assert_eq!(cli_locate["project"]["current_revision"]["id"], json!(fixture.v1_id));
    let cli_inspect = parse_cli_success(
        &run_cli(&["inspect", &fixture.folder, "--data", data.to_str().unwrap(), "--compact"]),
        "standalone CLI inspect",
    );
    assert_eq!(cli_inspect["project"]["id"], json!(fixture.project_id));
    assert!(!owner_dir.exists(), "standalone CLI read must not create owner endpoint dir");
    let cli_open = parse_cli_success(
        &run_cli(&["project", "open", &fixture.folder, "--data", data.to_str().unwrap()]),
        "standalone CLI open",
    );
    assert_eq!(cli_open["project"]["id"], json!(fixture.project_id));
    assert_eq!(cli_open["project"]["current_revision"]["id"], json!(fixture.v1_id));

    // Store lock held by another process with no owner endpoint: bounded old
    // store_locked error and zero writes, no owner dir fabricated.
    let manifest_before_lock = manifest_bytes(&data, &fixture.project_id);
    let workspace_before_lock = snapshot_tree(&workspace);
    let held = Store::open(&data).expect("hold store lock");
    let locked_input = apply_edit_input(
        &fixture.project_id,
        "locked-no-owner",
        json!(fixture.v1_id),
        json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
        "none",
        true,
    );
    let started = Instant::now();
    let locked_error = mcp
        .project_task(&fixture.folder, "apply_edit", Some(locked_input), false)
        .expect_error(&["store_locked"], "locked request without owner")
        .0;
    assert_eq!(locked_error["error"]["code"], json!("store_locked"));
    assert_eq!(
        locked_error["error"]["message"],
        json!("Cutline 数据目录正被另一个进程使用")
    );
    assert!(started.elapsed() >= Duration::from_millis(300), "owner rediscovery must be attempted");
    assert!(started.elapsed() < Duration::from_secs(5), "locked fallback must stay bounded");
    assert_eq!(manifest_bytes(&data, &fixture.project_id), manifest_before_lock);
    assert_eq!(snapshot_tree(&workspace), workspace_before_lock);
    assert!(!owner_dir.exists(), "failed routing must not create owner dir");

    // Desktop service started while the Store lock is held fails promptly and
    // does not create an owner endpoint or touch project files.
    let mut failed_service = clean_command();
    failed_service
        .arg("--desktop")
        .env("CUTLINE_DATA", &data)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = failed_service.spawn().expect("spawn failing service");
    let failed_status = wait_child_timeout(&mut child, Duration::from_secs(10))
        .expect("service start under lock must fail within bound");
    assert!(!failed_status.success(), "service under lock must exit non-zero");
    let failed_output = child.wait_with_output().expect("collect failed service output");
    let failed_stderr = String::from_utf8_lossy(&failed_output.stderr);
    assert!(
        failed_stderr.contains("另一个 Cutline 进程") || failed_stderr.contains("打开") || failed_stderr.contains("lock"),
        "unexpected start failure stderr: {failed_stderr}"
    );
    assert!(!owner_dir.exists(), "failed service must not leave owner endpoint");
    assert_eq!(manifest_bytes(&data, &fixture.project_id), manifest_before_lock);
    assert_eq!(snapshot_tree(&workspace), workspace_before_lock);
    drop(held);

    // Service starts later; the already-running standalone MCP client routes
    // new requests to the owner process (no restart needed).
    let service = RealService::start(&data, &[]);
    let mut owner = OwnerClient::connect(&data).expect("connect owner after late start");
    assert_eq!(owner.ping().expect("owner ping later start").service_pid, service.pid());
    let after_service_input = apply_edit_input(
        &fixture.project_id,
        "after-service-v2",
        json!(fixture.v1_id),
        json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
        "none",
        true,
    );
    let after_service = mcp
        .project_task(&fixture.folder, "apply_edit", Some(after_service_input), false)
        .expect_ok("MCP routes to service started later")
        .0;
    assert_eq!(after_service["commit"]["revision_number"], json!(2));
    let v2_id = after_service["commit"]["revision_id"].as_str().unwrap().to_string();
    let manifest_v2 = wait_manifest_current(&data, &fixture.project_id, &v2_id);
    assert_eq!(manifest_v2["revisions"].as_array().unwrap().len(), 2);
    let cli_online = parse_cli_success(
        &run_cli(&["project", "locate", &fixture.folder, "--data", data.to_str().unwrap()]),
        "CLI locate owner online",
    );
    assert_eq!(cli_online["project"]["current_revision"]["id"], json!(v2_id));

    // Legacy CLI project open while the same data owner is online preserves
    // the B07-frozen store_locked behavior and leaves the workspace unchanged.
    let tree_before_cli_open = snapshot_tree(&workspace);
    let manifest_before_cli_open = manifest_bytes(&data, &fixture.project_id);
    let cli_open_locked = run_cli(&["project", "open", &fixture.folder, "--data", data.to_str().unwrap()]);
    let cli_open_error = parse_cli_error(&cli_open_locked, "CLI open while owner online");
    assert_eq!(cli_open_error["error"]["code"], json!("store_locked"));
    assert_eq!(
        cli_open_error["error"]["message"],
        json!("Cutline 数据目录正被另一个进程使用")
    );
    assert_eq!(snapshot_tree(&workspace), tree_before_cli_open);
    assert_eq!(manifest_bytes(&data, &fixture.project_id), manifest_before_cli_open);

    // Stop the owner: the same MCP client falls back to standalone behavior
    // and can continue committing without restarting.
    let stderr = service.stop_graceful();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
    let after_stop_input = apply_edit_input(
        &fixture.project_id,
        "after-service-stop-v3",
        json!(v2_id),
        json!([{"op": "remove_range", "start_frame": 20, "end_frame": 25}]),
        "none",
        true,
    );
    let after_stop = mcp
        .project_task(&fixture.folder, "apply_edit", Some(after_stop_input), false)
        .expect_ok("MCP falls back to standalone after owner exit")
        .0;
    assert_eq!(after_stop["commit"]["revision_number"], json!(3));
    let v3_id = after_stop["commit"]["revision_id"].as_str().unwrap().to_string();
    let manifest_v3 = wait_manifest_current(&data, &fixture.project_id, &v3_id);
    assert_eq!(manifest_v3["revisions"].as_array().unwrap().len(), 3);
    let cli_standalone_again = parse_cli_success(
        &run_cli(&["project", "locate", &fixture.folder, "--data", data.to_str().unwrap()]),
        "CLI locate after owner stop",
    );
    assert_eq!(cli_standalone_again["project"]["current_revision"]["id"], json!(v3_id));

    let (status, stderr) = mcp.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "mcp exit: {stderr}");
    assert!(stderr.is_empty(), "mcp stderr: {stderr}");
}

fn real_ffmpeg() -> String {
    let output = Command::new("sh")
        .args(["-c", "command -v ffmpeg"])
        .output()
        .expect("locate ffmpeg");
    assert!(output.status.success(), "ffmpeg not found on PATH");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn write_blocking_program_wrapper(path: &Path, real: &str) {
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "-version" ]; then
  exec '{real}' "$@"
fi
if [ -f "$CUTLINE_TEST_BLOCK_DIR/block" ]; then
  echo "$$" > "$CUTLINE_TEST_BLOCK_DIR/ready-$$"
  while [ -f "$CUTLINE_TEST_BLOCK_DIR/block" ]; do
    sleep 0.05
  done
fi
exec '{real}' "$@"
"#
    );
    fs::write(path, script).expect("write blocking wrapper");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod wrapper");
}

#[test]
fn owner_cancel_kill_preserves_committed_edit_and_replays_original() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let markers = temp.path().join("ffmpeg-markers");
    fs::create_dir_all(&markers).unwrap();
    let wrapper = temp.path().join("ffmpeg-wrapper.sh");
    write_blocking_program_wrapper(&wrapper, &real_ffmpeg());
    let markers_text = markers.to_str().unwrap().to_string();
    let wrapper_text = wrapper.to_str().unwrap().to_string();
    let service = RealService::start(
        &data,
        &[
            ("FFMPEG", wrapper_text.as_str()),
            ("CUTLINE_TEST_BLOCK_DIR", markers_text.as_str()),
        ],
    );
    let service_pid = service.pid();
    let mut mcp = McpClient::spawn(&data);
    mcp.initialize();
    let fixture = create_v1_with_caption(&mut mcp, &workspace, &data, &source);
    let project_id = fixture.project_id.clone();
    let v1_id = fixture.v1_id.clone();
    let folder = fixture.folder.clone();

    clear_ready_markers(&markers);
    fs::write(markers.join("block"), b"1").expect("block ffmpeg preview");
    let input = apply_edit_input(
        &project_id,
        "r2-commit-preview-cancel-kill",
        json!(v1_id),
        json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
        "none",
        true,
    );
    let submitted = mcp
        .project_task(&folder, "apply_edit", Some(input.clone()), true)
        .expect_ok("submit blocking preview edit job")
        .0;
    let job_id = submitted["job_id"].as_str().expect("job id").to_string();
    let manifest_v2 = wait_manifest_revision_count(&data, &project_id, 2);
    let v2_id = manifest_v2["revisions"][1]["id"].as_str().unwrap().to_string();
    let marker_pids = wait_marker_pids(&markers, 1, Duration::from_secs(20));
    let preview_pid = marker_pids[0];
    assert_eq!(manifest_v2["current"], json!(v2_id));

    // Freeze owner service: job_cancel must report pending_verification.
    let stop_status = Command::new("kill")
        .args(["-STOP", &service_pid.to_string()])
        .status()
        .expect("send SIGSTOP");
    assert!(stop_status.success());
    let cancel_payload = mcp
        .tool_call("job_cancel", json!({"job_id": job_id}))
        .expect_ok("job_cancel frozen owner")
        .0;
    assert_eq!(cancel_payload["state"], json!("running"), "{cancel_payload}");
    assert_eq!(cancel_payload["cancel_requested"], json!(true));
    assert_eq!(cancel_payload["cancel_confirmation"], json!("pending_verification"));
    assert_eq!(cancel_payload["finished_at"], Value::Null);

    // SIGKILL owner: response is lost; durable v2 commit remains on disk.
    let stderr = service.force_kill();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
    let _ = Command::new("kill")
        .args(["-KILL", &preview_pid.to_string()])
        .status();
    let _ = fs::remove_file(markers.join("block"));
    wait_pid_gone(preview_pid, Duration::from_secs(5));
    let manifest_after_kill = read_manifest(&data, &project_id);
    assert_eq!(manifest_after_kill["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(manifest_after_kill["current"], json!(v2_id));

    // The job must not settle as a false `cancelled`; it recovers the durable
    // commit credential from the ledger/disk.
    let final_status = poll_job_terminal(&mut mcp, &job_id, Duration::from_secs(20));
    assert_eq!(final_status["state"], json!("completed"), "{final_status}");
    assert_eq!(final_status["error"], Value::Null, "{final_status}");
    let result = &final_status["result"];
    let commit = result
        .get("commit")
        .expect("recovered job result must carry commit credential");
    assert_eq!(commit["committed"], json!(true), "{final_status}");
    assert_eq!(commit["revision_id"], json!(v2_id), "{final_status}");
    assert_eq!(commit["revision_number"], json!(2));
    assert_eq!(commit["request_id"], json!("r2-commit-preview-cancel-kill"));
    if result["ok"] == json!(false) {
        assert_eq!(result["error"]["code"], json!("preview_failed"), "{final_status}");
        assert_eq!(commit["preview_state"], json!("failed"), "{final_status}");
    } else {
        assert_eq!(result["ok"], json!(true));
    }

    // Replaying the same business request_id from a new process returns the
    // original v2 without adding another version.
    let mut replay_client = McpClient::spawn(&data);
    replay_client.initialize();
    let replay_reply = replay_client.project_task(&folder, "apply_edit", Some(input), false);
    let replay = match replay_reply {
        Reply::Tool { is_error: false, payload, .. } if payload["ok"] == json!(true) => payload,
        Reply::Tool { is_error: true, payload, .. }
            if payload["error"]["code"] == json!("preview_failed") =>
        {
            payload
        }
        other => panic!("replay committed edit after owner kill: {other:?}"),
    };
    assert_eq!(replay["commit"]["replayed"], json!(true));
    assert_eq!(replay["commit"]["revision_id"], json!(v2_id));
    assert_eq!(replay["commit"]["revision_number"], json!(2));
    let manifest_final = read_manifest(&data, &project_id);
    assert_eq!(manifest_final["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(manifest_final["current"], json!(v2_id));

    let (status_replay, stderr_replay) = replay_client.wait_exit(Duration::from_secs(10));
    assert!(status_replay.success(), "{stderr_replay}");
    assert!(stderr_replay.is_empty(), "{stderr_replay}");
    let (status, stderr) = mcp.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn owner_busy_workers_keep_ping_control_and_cli_locate_responsive() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace1 = temp.path().join("media1");
    let workspace2 = temp.path().join("media2");
    fs::create_dir_all(&workspace1).unwrap();
    fs::create_dir_all(&workspace2).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let markers = temp.path().join("ffprobe-markers");
    fs::create_dir_all(&markers).unwrap();
    let wrapper = temp.path().join("ffprobe-wrapper.sh");
    write_blocking_program_wrapper(&wrapper, &real_ffprobe());
    let markers_text = markers.to_str().unwrap().to_string();
    let wrapper_text = wrapper.to_str().unwrap().to_string();
    let service = RealService::start(
        &data,
        &[
            ("FFPROBE", wrapper_text.as_str()),
            ("CUTLINE_TEST_BLOCK_DIR", markers_text.as_str()),
        ],
    );
    let mut mcp = McpClient::spawn(&data);
    mcp.initialize();
    let fixture1 = create_v1_with_caption(&mut mcp, &workspace1, &data, &source);
    let mut helper = McpClient::spawn(&data);
    helper.initialize();
    let fixture2 = create_v1_with_caption(&mut helper, &workspace2, &data, &source);

    fs::copy(&source, workspace1.join("block-a.mp4")).unwrap();
    fs::copy(&source, workspace2.join("block-b.mp4")).unwrap();
    clear_ready_markers(&markers);
    fs::write(markers.join("block"), b"1").expect("block workers");
    let block_a = spawn_owner_tool_call(
        &data,
        "raw-block-a",
        ToolCall::ProjectTask {
            folder: fixture1.folder.clone(),
            action: ProjectTaskAction::Import {
                kind: TaskImportKind::Video,
                path: "block-a.mp4".into(),
                name: None,
                compact: true,
            },
            job: false,
        },
    );
    let block_b = spawn_owner_tool_call(
        &data,
        "raw-block-b",
        ToolCall::ProjectTask {
            folder: fixture2.folder.clone(),
            action: ProjectTaskAction::Import {
                kind: TaskImportKind::Video,
                path: "block-b.mp4".into(),
                name: None,
                compact: true,
            },
            job: false,
        },
    );
    wait_marker_pids(&markers, 2, Duration::from_secs(20));

    // Ping is independent of the business worker pool.
    let ping_started = Instant::now();
    let mut ping_client = OwnerClient::connect_with_timeout(&data, Duration::from_secs(1))
        .expect("connect for ping");
    ping_client.set_timeout(Duration::from_secs(1)).expect("ping timeout");
    let ping = ping_client.ping().expect("ping while workers busy");
    assert_eq!(ping.service_pid, service.pid());
    assert!(ping_started.elapsed() < Duration::from_secs(1), "ping waited for business workers");

    // CLI locate runs on the control path and stays responsive.
    let locate_started = Instant::now();
    let (code, stdout, stderr, timed_out) = run_cli_bounded(
        &[
            "project",
            "locate",
            &fixture1.folder,
            "--data",
            data.to_str().unwrap(),
        ],
        Duration::from_secs(4),
    );
    assert!(!timed_out, "CLI locate hung while business workers busy: {stderr}");
    assert_eq!(code, Some(0), "CLI locate failed: {stderr}");
    let located: Value = serde_json::from_str(stdout.trim_end()).expect("locate json");
    assert_eq!(located["project"]["id"], json!(fixture1.project_id));
    assert!(locate_started.elapsed() < Duration::from_secs(3));

    // MCP project_locate uses the owner locate fast path too.
    let (located_mcp, _) = mcp
        .tool_call("project_locate", json!({"folder": fixture1.folder}))
        .expect_ok("MCP project_locate while owner busy");
    assert_eq!(located_mcp["project"]["id"], json!(fixture1.project_id));

    // A business request that cannot start within the queue wait returns a
    // structured retryable owner_busy, not a misleading store_locked.
    let preview_started = Instant::now();
    let busy_error = mcp
        .project_task(
            &fixture1.folder,
            "preview",
            Some(json!({"version": fixture1.v1_id})),
            false,
        )
        .expect_error(&["owner_busy"], "MCP business request while owner workers busy")
        .0;
    assert_eq!(busy_error["error"]["code"], json!("owner_busy"));
    assert_eq!(busy_error["error"]["retryable"], json!(true));
    assert!(
        preview_started.elapsed() < Duration::from_secs(3),
        "queue wait must be bounded: {:?}",
        preview_started.elapsed()
    );

    // Owner still holds the unique Store lock and no edit executed.
    assert!(cutline::store::Store::open(&data).is_err());
    assert_eq!(
        read_manifest(&data, &fixture1.project_id)["revisions"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        read_manifest(&data, &fixture2.project_id)["revisions"].as_array().unwrap().len(),
        1
    );

    fs::remove_file(markers.join("block")).expect("remove block");
    assert_eq!(block_a.recv_timeout(Duration::from_secs(20)).expect("blocker A"), "ok");
    assert_eq!(block_b.recv_timeout(Duration::from_secs(20)).expect("blocker B"), "ok");
    let preview_after = mcp
        .project_task(
            &fixture1.folder,
            "preview",
            Some(json!({"version": fixture1.v1_id})),
            false,
        )
        .expect_ok("preview after worker release")
        .0;
    assert_eq!(preview_after["result"]["version"]["id"], json!(fixture1.v1_id));
    assert_eq!(preview_after["result"]["preview_status"]["state"], json!("playable"));

    // Owner shutdown with long-running worker tasks is bounded; queued callers
    // return promptly and no late execution occurs.
    fs::copy(&source, workspace1.join("block-c.mp4")).unwrap();
    fs::copy(&source, workspace2.join("block-d.mp4")).unwrap();
    clear_ready_markers(&markers);
    fs::write(markers.join("block"), b"1").expect("block again");
    let block_c = spawn_owner_tool_call(
        &data,
        "raw-block-c",
        ToolCall::ProjectTask {
            folder: fixture1.folder.clone(),
            action: ProjectTaskAction::Import {
                kind: TaskImportKind::Video,
                path: "block-c.mp4".into(),
                name: None,
                compact: true,
            },
            job: false,
        },
    );
    let block_d = spawn_owner_tool_call(
        &data,
        "raw-block-d",
        ToolCall::ProjectTask {
            folder: fixture2.folder.clone(),
            action: ProjectTaskAction::Import {
                kind: TaskImportKind::Video,
                path: "block-d.mp4".into(),
                name: None,
                compact: true,
            },
            job: false,
        },
    );
    let blocker_pids = wait_marker_pids(&markers, 2, Duration::from_secs(20));
    let queued_edit_call = ToolCall::ProjectTask {
        folder: fixture1.folder.clone(),
        action: ProjectTaskAction::Edit {
            input: apply_edit_input(
                &fixture1.project_id,
                "queued-shutdown-edit",
                json!(fixture1.v1_id),
                json!([{"op": "remove_range", "start_frame": 10, "end_frame": 12}]),
                "none",
                true,
            ),
        },
        job: false,
    };
    let queued_rx = spawn_owner_tool_call(&data, "queued-shutdown-request", queued_edit_call);
    let stop_started = Instant::now();
    let stderr = service.stop_graceful();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
    assert!(
        stop_started.elapsed() < Duration::from_secs(10),
        "owner shutdown must be bounded with busy workers"
    );
    let queued_outcome = queued_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("queued request must settle on owner shutdown");
    assert!(
        matches!(
            queued_outcome.as_str(),
            "owner_shutdown" | "owner_unavailable" | "disconnected" | "cancelled"
        ),
        "unexpected queued shutdown outcome: {queued_outcome}"
    );
    let _ = (block_c.recv_timeout(Duration::from_secs(5)), block_d.recv_timeout(Duration::from_secs(5)));
    for pid in blocker_pids {
        wait_pid_gone(pid, Duration::from_secs(5));
    }
    let _ = fs::remove_file(markers.join("block"));
    let manifest1 = read_manifest(&data, &fixture1.project_id);
    let manifest2 = read_manifest(&data, &fixture2.project_id);
    assert_eq!(manifest1["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(manifest2["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(manifest1["current"], json!(fixture1.v1_id));
    assert_eq!(manifest2["current"], json!(fixture2.v1_id));

    let _ = mcp.wait_exit(Duration::from_secs(10));
    let _ = helper.wait_exit(Duration::from_secs(10));
}

#[test]
fn owner_retrieval_compact_proof_and_view_frames_recipes_are_accurate() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let mut setup = McpClient::spawn(&data);
    setup.initialize();
    let fixture = create_v1_with_caption(&mut setup, &workspace, &data, &source);
    let (setup_status, setup_stderr) = setup.wait_exit(Duration::from_secs(10));
    assert!(setup_status.success(), "{setup_stderr}");

    let app = make_in_process_app(&data);
    let config = OwnerConfig {
        transport: TransportConfig {
            max_request_bytes: 4 * 1024 * 1024,
            max_response_bytes: 4096,
        },
        request_timeout: Duration::from_secs(4),
        operation_timeout: Duration::from_secs(60),
        ..OwnerConfig::default()
    };
    let server = OwnerServer::start_with_config(app.clone(), config).expect("start owner");
    let mut client = OwnerClient::connect(&data).expect("connect owner");
    client.set_timeout(Duration::from_secs(30)).expect("timeout");

    let expect_value = |result: Result<OwnerToolResult, cutline::session::transport::owner::OwnerError>, what: &str| -> Value {
        match result.unwrap_or_else(|error| panic!("{what}: owner error {error}")) {
            OwnerToolResult::Value(value) => value,
            OwnerToolResult::Error(error) => panic!("{what}: unexpected tool error {error:?}"),
        }
    };
    let parse_proof_frames = |value: &Value| -> Vec<i64> {
        if let Some(frames) = value["result"]
            .get("proof_frames")
            .and_then(Value::as_array)
        {
            return frames
                .iter()
                .filter_map(Value::as_i64)
                .collect::<Vec<_>>();
        }
        let text = value["result"].as_str().expect("compact proof result text");
        let line = text
            .lines()
            .find_map(|line| line.trim().strip_prefix("Proof frames:"))
            .expect("Proof frames line");
        let frames: Value = serde_json::from_str(line.trim()).expect("proof frames json");
        frames
            .as_array()
            .expect("frames array")
            .iter()
            .filter_map(Value::as_i64)
            .collect()
    };

    // Compact proof: frames live in compact text `Proof frames:`; retrieval
    // must carry exact frames/id/target/action for executable refetch.
    let v2_input = apply_edit_input(
        &fixture.project_id,
        "retrieval-compact-proof",
        json!(fixture.v1_id),
        json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
        "changed",
        true,
    );
    let v2 = expect_value(
        client.tool_call(
            "retrieval-compact-proof-call",
            &ToolCall::ProjectTask {
                folder: fixture.folder.clone(),
                action: ProjectTaskAction::Edit { input: v2_input },
                job: false,
            },
        ),
        "compact proof edit",
    );
    assert_eq!(v2["images_omitted"], json!(true), "{v2}");
    assert_eq!(v2["images_omitted_reason"], json!("output_too_large"));
    assert!(v2["images_omitted_count"].as_u64().unwrap_or(0) >= 1);
    assert!(v2.get("retrieval_request").is_none());
    let v2_id = v2["commit"]["revision_id"].as_str().unwrap().to_string();
    assert_eq!(v2_id.len(), 36);
    let frames = parse_proof_frames(&v2);
    assert!(!frames.is_empty());
    let retrieval = &v2["retrieval"];
    assert_eq!(retrieval["tool"], json!("project_task"));
    assert_eq!(retrieval["action"], json!("view_frames"));
    assert_eq!(retrieval["input"]["target"], json!("timeline"));
    assert_eq!(retrieval["input"]["id"], json!(v2_id));
    assert_eq!(retrieval["input"]["compact"], json!(true));
    assert_eq!(
        retrieval["input"]["frames"],
        json!(frames.clone().into_iter().map(Value::from).collect::<Vec<_>>())
    );

    // Retrieval recipe is executable on the same owner channel.
    let retrieved = expect_value(
        client.tool_call(
            "retrieval-compact-proof-refetch",
            &ToolCall::ProjectTask {
                folder: fixture.folder.clone(),
                action: ProjectTaskAction::ViewFrames {
                    target: Some(TaskSampleTarget::Timeline),
                    id: Some(v2_id.clone()),
                    frames: Some(frames),
                    start_frame: None,
                    end_frame: None,
                    count: None,
                    cols: None,
                    compact: true,
                },
                job: false,
            },
        ),
        "executable proof retrieval",
    );
    assert_eq!(retrieved["ok"], json!(true), "{retrieved}");
    assert_eq!(retrieved["images_omitted"], json!(true), "{retrieved}");
    assert_eq!(retrieved["project"]["current_revision"]["id"], json!(v2_id));

    // Non-compact proof: result carries proof_frames array; retrieval keeps it.
    let v3_input = apply_edit_input(
        &fixture.project_id,
        "retrieval-noncompact-proof",
        json!(v2_id),
        json!([{"op": "remove_range", "start_frame": 20, "end_frame": 25}]),
        "changed",
        false,
    );
    let v3 = expect_value(
        client.tool_call(
            "retrieval-noncompact-proof-call",
            &ToolCall::ProjectTask {
                folder: fixture.folder.clone(),
                action: ProjectTaskAction::Edit { input: v3_input },
                job: false,
            },
        ),
        "noncompact proof edit",
    );
    assert_eq!(v3["images_omitted"], json!(true), "{v3}");
    let v3_id = v3["commit"]["revision_id"].as_str().unwrap().to_string();
    assert_ne!(v3_id, v2_id);
    let frames_v3 = parse_proof_frames(&v3);
    assert!(!frames_v3.is_empty());
    assert_eq!(
        v3["retrieval"]["input"]["frames"],
        json!(frames_v3.iter().copied().map(Value::from).collect::<Vec<_>>())
    );
    assert_eq!(v3["retrieval"]["input"]["id"], json!(v3_id));

    // Timeline view_frames (explicit frames) retrieval keeps target/id/frames.
    let timeline_view = expect_value(
        client.tool_call(
            "retrieval-timeline-view",
            &ToolCall::ProjectTask {
                folder: fixture.folder.clone(),
                action: ProjectTaskAction::ViewFrames {
                    target: Some(TaskSampleTarget::Timeline),
                    id: Some(v3_id.clone()),
                    frames: Some(vec![0, 5]),
                    start_frame: None,
                    end_frame: None,
                    count: None,
                    cols: None,
                    compact: false,
                },
                job: false,
            },
        ),
        "timeline view_frames",
    );
    assert_eq!(timeline_view["images_omitted"], json!(true), "{timeline_view}");
    assert_eq!(timeline_view["retrieval"]["input"]["target"], json!("timeline"));
    assert_eq!(timeline_view["retrieval"]["input"]["id"], json!(v3_id));
    assert_eq!(timeline_view["retrieval"]["input"]["frames"], json!([0, 5]));

    // Source view_frames retrieval carries target source and resolved asset id.
    let asset_id = read_manifest(&data, &fixture.project_id)["assets"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let source_view = expect_value(
        client.tool_call(
            "retrieval-source-view",
            &ToolCall::ProjectTask {
                folder: fixture.folder.clone(),
                action: ProjectTaskAction::ViewFrames {
                    target: Some(TaskSampleTarget::Source),
                    id: Some("a1".into()),
                    frames: Some(vec![0]),
                    start_frame: None,
                    end_frame: None,
                    count: None,
                    cols: None,
                    compact: true,
                },
                job: false,
            },
        ),
        "source view_frames",
    );
    assert_eq!(source_view["images_omitted"], json!(true), "{source_view}");
    assert_eq!(source_view["retrieval"]["input"]["target"], json!("source"));
    assert_eq!(source_view["retrieval"]["input"]["id"], json!(asset_id));
    assert_eq!(source_view["retrieval"]["input"]["frames"], json!([0]));
    let source_refetch = expect_value(
        client.tool_call(
            "retrieval-source-refetch",
            &ToolCall::ProjectTask {
                folder: fixture.folder.clone(),
                action: ProjectTaskAction::ViewFrames {
                    target: Some(TaskSampleTarget::Source),
                    id: Some(asset_id),
                    frames: Some(vec![0]),
                    start_frame: None,
                    end_frame: None,
                    count: None,
                    cols: None,
                    compact: true,
                },
                job: false,
            },
        ),
        "source refetch",
    );
    assert_eq!(source_refetch["ok"], json!(true));

    // Storyboard selector metadata is retained when no explicit frames list.
    let storyboard = expect_value(
        client.tool_call(
            "retrieval-timeline-storyboard",
            &ToolCall::ProjectTask {
                folder: fixture.folder.clone(),
                action: ProjectTaskAction::ViewFrames {
                    target: Some(TaskSampleTarget::Timeline),
                    id: Some(v3_id.clone()),
                    frames: None,
                    start_frame: Some(0),
                    end_frame: Some(20),
                    count: Some(4),
                    cols: Some(2),
                    compact: true,
                },
                job: false,
            },
        ),
        "timeline storyboard",
    );
    assert_eq!(storyboard["images_omitted"], json!(true), "{storyboard}");
    assert_eq!(storyboard["retrieval"]["input"]["target"], json!("timeline"));
    assert_eq!(storyboard["retrieval"]["input"]["id"], json!(v3_id));
    assert_eq!(storyboard["retrieval"]["input"]["start_frame"], json!(0));
    assert_eq!(storyboard["retrieval"]["input"]["end_frame"], json!(20));
    assert_eq!(storyboard["retrieval"]["input"]["count"], json!(4));
    assert_eq!(storyboard["retrieval"]["input"]["cols"], json!(2));
    assert!(storyboard["retrieval"]["input"].get("frames").is_none());

    server.shutdown_and_join().expect("shutdown owner");
    drop(app);
}

#[test]
fn owner_cancel_tombstone_and_retrying_monitor_prevent_lost_cancel_race() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let service = RealService::start(&data, &[]);
    let mut mcp = McpClient::spawn(&data);
    mcp.initialize();
    let fixture = create_v1_with_caption(&mut mcp, &workspace, &data, &source);
    let manifest_before = manifest_bytes(&data, &fixture.project_id);
    let canonical_data = fs::canonicalize(&data).expect("canonical data");
    let data_text = canonical_data.to_str().unwrap().to_string();
    let edit_call = ToolCall::ProjectTask {
        folder: fixture.folder.clone(),
        action: ProjectTaskAction::Edit {
            input: apply_edit_input(
                &fixture.project_id,
                "tombstone-business-id",
                json!(fixture.v1_id),
                json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
                "none",
                true,
            ),
        },
        job: false,
    };
    let call_value = serde_json::to_value(&edit_call).expect("serialize call");

    // Server tombstone: cancel arrives before tool.call and must reject it.
    let cancel_first = json!({
        "id": 10,
        "method": "request.cancel",
        "params": {
            "protocol_version": OWNER_PROTOCOL_VERSION,
            "data_dir": data_text,
            "request_id": "tombstone-transport-id",
        }
    });
    let reply = raw_owner_request(&service.endpoint, &cancel_first);
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["result"]["cancelled"], json!(false));
    let late_call = json!({
        "id": 11,
        "method": OWNER_METHOD_TOOL_CALL,
        "params": {
            "protocol_version": OWNER_PROTOCOL_VERSION,
            "data_dir": canonical_data.to_str().unwrap(),
            "request_id": "tombstone-transport-id",
            "call": call_value,
        }
    });
    let rejected = raw_owner_request(&service.endpoint, &late_call);
    assert_eq!(rejected["ok"], json!(false), "{rejected}");
    assert_eq!(rejected["error"]["code"], json!("cancelled"), "{rejected}");
    assert_eq!(manifest_bytes(&data, &fixture.project_id), manifest_before);

    // begin + cancel before tool.call: cancel removes the unattached active
    // entry, records a tombstone and the later tool.call is rejected.
    let mut begin_client = OwnerClient::connect(&data).expect("connect begin/cancel");
    begin_client
        .begin_request("begin-cancel-transport-id")
        .expect("begin request");
    assert!(
        begin_client
            .cancel_request("begin-cancel-transport-id")
            .expect("cancel before call")
    );
    let mut late_client = OwnerClient::connect(&data).expect("connect late call");
    late_client.set_timeout(Duration::from_secs(5)).expect("timeout");
    let late = late_client.tool_call("begin-cancel-transport-id", &edit_call);
    match late {
        Err(error) => assert_eq!(error.code(), "cancelled", "{error}"),
        Ok(_) => panic!("tool.call after begin+cancel must be rejected"),
    }
    assert_eq!(manifest_bytes(&data, &fixture.project_id), manifest_before);

    // Controlled owner endpoint: fake supports ping/begin/cancel/tool.call;
    // first cancel reports cancelled=false, second true; tool.call blocks until
    // cancellation is confirmed. Monitor must retry until confirmed.
    #[derive(Default)]
    struct FakeState {
        begin_seen: bool,
        cancel_attempts: usize,
        tool_calls: Vec<Value>,
        stop: bool,
    }
    let state = Arc::new((StdMutex::new(FakeState::default()), std::sync::Condvar::new()));
    let endpoint = service.endpoint.clone();
    let real_socket = endpoint.with_extension("sock.real");
    fs::rename(&endpoint, &real_socket).expect("move real owner socket aside");
    let listener = UnixListener::bind(&endpoint).expect("bind fake owner socket");
    fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let fake_data_dir = canonical_data.clone();
    let fake_thread_state = state.clone();
    let fake_thread = thread::spawn(move || {
        let handle_conn = Arc::new(move |stream: UnixStream, state: Arc<(StdMutex<FakeState>, std::sync::Condvar)>| {
            let mut reader = BufReader::new(stream.try_clone().expect("clone fake stream"));
            let mut writer = stream;
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                let Ok(request) = serde_json::from_str::<Value>(line.trim_end()) else {
                    return;
                };
                let id = request["id"].clone();
                let response = match request["method"].as_str().unwrap_or("") {
                    "owner.ping" => json!({
                        "id": id,
                        "ok": true,
                        "result": {
                            "protocol_version": OWNER_PROTOCOL_VERSION,
                            "service_pid": std::process::id(),
                            "instance_id": "fake-race",
                            "data_dir": fake_data_dir.clone(),
                            "read_only": true,
                        }
                    }),
                    "request.begin" => {
                        let mut guard = state.0.lock().unwrap();
                        guard.begin_seen = true;
                        state.1.notify_all();
                        json!({"id": id, "ok": true, "result": {"armed": true}})
                    }
                    "request.cancel" => {
                        let mut guard = state.0.lock().unwrap();
                        guard.cancel_attempts += 1;
                        let confirmed = guard.cancel_attempts >= 2;
                        state.1.notify_all();
                        json!({"id": id, "ok": true, "result": {"cancelled": confirmed}})
                    }
                    "tool.call" => {
                        let mut guard = state.0.lock().unwrap();
                        guard.tool_calls.push(request["params"].clone());
                        while guard.cancel_attempts < 2 && !guard.stop {
                            guard = state.1.wait(guard).unwrap();
                        }
                        json!({
                            "id": id,
                            "ok": false,
                            "error": {"code": "cancelled", "message": "fake cancelled"}
                        })
                    }
                    _ => json!({
                        "id": id,
                        "ok": false,
                        "error": {"code": "unknown_method", "message": "unknown"}
                    }),
                };
                let text = format!("{}\n", response);
                if writer.write_all(text.as_bytes()).is_err() || writer.flush().is_err() {
                    return;
                }
            }
        });
        let mut conns = Vec::new();
        while !fake_thread_state.0.lock().unwrap().stop {
            match accept_blocking_stream(&listener) {
                Ok(stream) => {
                    let state = fake_thread_state.clone();
                    let handler = handle_conn.clone();
                    conns.push(thread::spawn(move || handler(stream, state)));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        for conn in conns {
            let _ = conn.join();
        }
    });

    let race_input = apply_edit_input(
        &fixture.project_id,
        "race-job",
        json!(fixture.v1_id),
        json!([{"op": "remove_range", "start_frame": 10, "end_frame": 12}]),
        "none",
        true,
    );
    let submitted = mcp
        .project_task(&fixture.folder, "apply_edit", Some(race_input), true)
        .expect_ok("submit race job")
        .0;
    let job_id = submitted["job_id"].as_str().expect("race job id").to_string();
    let begin_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if state.0.lock().unwrap().begin_seen {
            break;
        }
        assert!(Instant::now() < begin_deadline, "owner begin not seen");
        thread::sleep(Duration::from_millis(5));
    }
    let cancel_payload = mcp
        .tool_call("job_cancel", json!({"job_id": job_id}))
        .expect_ok("job_cancel race")
        .0;
    assert!(
        matches!(cancel_payload["state"].as_str(), Some("cancelled" | "completed" | "failed")),
        "{cancel_payload}"
    );
    {
        let guard = state.0.lock().unwrap();
        assert!(guard.cancel_attempts >= 2, "cancel monitor must retry until confirmed: {guard_cancel:?}", guard_cancel = guard.cancel_attempts);
        assert!(!guard.tool_calls.is_empty(), "fake should have received the routed call before cancellation");
    }
    // Fake never executed business; manifest remains untouched.
    assert_eq!(manifest_bytes(&data, &fixture.project_id), manifest_before);
    {
        let mut guard = state.0.lock().unwrap();
        guard.stop = true;
        state.1.notify_all();
    }
    let _ = fs::remove_file(&endpoint);
    fake_thread.join().expect("join fake thread");
    let _ = fs::rename(&real_socket, &endpoint);

    let (status, stderr) = mcp.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    let stderr = service.stop_graceful();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
}

#[test]
fn owner_cancel_kill_uncommitted_edit_confirms_cancelled_and_retry_succeeds() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let service = RealService::start(&data, &[]);
    let mut mcp = McpClient::spawn(&data);
    mcp.initialize();
    let fixture = create_v1_with_caption(&mut mcp, &workspace, &data, &source);
    let manifest_before = manifest_bytes(&data, &fixture.project_id);
    let canonical_data = fs::canonicalize(&data).expect("canonical data");

    #[derive(Default)]
    struct FakeState {
        tool_seen: bool,
        cancel_seen: bool,
        stop: bool,
    }
    let state = Arc::new((StdMutex::new(FakeState::default()), std::sync::Condvar::new()));
    let endpoint = service.endpoint.clone();
    let real_socket = endpoint.with_extension("sock.real");
    fs::rename(&endpoint, &real_socket).expect("move owner socket aside");
    let listener = UnixListener::bind(&endpoint).expect("bind fake owner");
    fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let fake_data_dir = canonical_data.clone();
    let fake_state = state.clone();
    let fake_thread = thread::spawn(move || {
        let handler_state = fake_state.clone();
        let handler = Arc::new(move |stream: UnixStream, conn_state: Arc<(StdMutex<FakeState>, std::sync::Condvar)>| {
            let mut stream = stream;
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                let Ok(request) = serde_json::from_str::<Value>(line.trim_end()) else {
                    return;
                };
                let id = request["id"].clone();
                let method = request["method"].as_str().unwrap_or("");
                let response = match method {
                    "owner.ping" => json!({
                        "id": id,
                        "ok": true,
                        "result": {
                            "protocol_version": OWNER_PROTOCOL_VERSION,
                            "service_pid": std::process::id(),
                            "instance_id": "fake-uncommitted",
                            "data_dir": fake_data_dir,
                            "read_only": true,
                        }
                    }),
                    "request.begin" => {
                        let mut guard = conn_state.0.lock().unwrap();
                        guard.tool_seen = guard.tool_seen || false;
                        drop(guard);
                        json!({"id": id, "ok": true, "result": {"armed": true}})
                    }
                    "request.cancel" => {
                        let mut guard = conn_state.0.lock().unwrap();
                        guard.cancel_seen = true;
                        conn_state.1.notify_all();
                        json!({"id": id, "ok": true, "result": {"cancelled": true}})
                    }
                    "tool.call" => {
                        {
                            let mut guard = conn_state.0.lock().unwrap();
                            guard.tool_seen = true;
                            conn_state.1.notify_all();
                            while !guard.cancel_seen && !guard.stop {
                                guard = conn_state.1.wait(guard).unwrap();
                            }
                            if guard.stop {
                                return;
                            }
                        }
                        // Simulate the owner dying mid-edit: close without response.
                        drop(stream);
                        return;
                    }
                    _ => json!({
                        "id": id,
                        "ok": false,
                        "error": {"code": "unknown_method", "message": "unknown"}
                    }),
                };
                let text = format!("{}\n", response);
                if stream.write_all(text.as_bytes()).is_err() || stream.flush().is_err() {
                    return;
                }
            }
        });
        let mut conns = Vec::new();
        while !handler_state.0.lock().unwrap().stop {
            match accept_blocking_stream(&listener) {
                Ok(stream) => {
                    let state = handler_state.clone();
                    let handler = handler.clone();
                    conns.push(thread::spawn(move || handler(stream, state)));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        for conn in conns {
            let _ = conn.join();
        }
    });

    let edit_input = apply_edit_input(
        &fixture.project_id,
        "uncommitted-kill-edit",
        json!(fixture.v1_id),
        json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
        "none",
        true,
    );
    let submitted = mcp
        .project_task(&fixture.folder, "apply_edit", Some(edit_input.clone()), true)
        .expect_ok("submit fake uncommitted edit job")
        .0;
    let job_id = submitted["job_id"].as_str().unwrap().to_string();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if state.0.lock().unwrap().tool_seen {
            break;
        }
        assert!(Instant::now() < deadline, "fake owner did not receive tool.call");
        thread::sleep(Duration::from_millis(5));
    }
    let cancel_payload = mcp
        .tool_call("job_cancel", json!({"job_id": job_id}))
        .expect_ok("job_cancel fake uncommitted edit")
        .0;
    assert_eq!(cancel_payload["state"], json!("running"), "{cancel_payload}");
    assert_eq!(cancel_payload["cancel_confirmation"], json!("pending_verification"));
    // The fake connection closed; kill the real Store-holder to release the
    // lock so the client can verify the durable ledger is uncommitted.
    let stderr = service.force_kill();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
    let final_status = poll_job_terminal(&mut mcp, &job_id, Duration::from_secs(20));
    assert_eq!(final_status["state"], json!("cancelled"), "{final_status}");
    assert_eq!(final_status["result"], Value::Null);
    assert_eq!(final_status["error"], Value::Null);
    assert_eq!(manifest_bytes(&data, &fixture.project_id), manifest_before);

    {
        let mut guard = state.0.lock().unwrap();
        guard.stop = true;
        state.1.notify_all();
    }
    let _ = fs::remove_file(&endpoint);
    fake_thread.join().expect("join fake thread");

    // The server never committed: the same request_id is not burned and a
    // fresh standalone retry commits v2 once.
    let mut retry_client = McpClient::spawn(&data);
    retry_client.initialize();
    let retried = retry_client
        .project_task(&fixture.folder, "apply_edit", Some(edit_input), false)
        .expect_ok("retry uncommitted edit after owner kill")
        .0;
    assert_eq!(retried["commit"]["revision_number"], json!(2));
    let v2_id = retried["commit"]["revision_id"].as_str().unwrap().to_string();
    let manifest_after = read_manifest(&data, &fixture.project_id);
    assert_eq!(manifest_after["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(manifest_after["current"], json!(v2_id));

    let _ = retry_client.wait_exit(Duration::from_secs(10));
    let (status, stderr) = mcp.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn owner_cancel_kill_after_published_export_recovers_published_result() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let service = RealService::start(&data, &[]);
    let mut mcp = McpClient::spawn(&data);
    mcp.initialize();
    let fixture = create_v1_with_caption(&mut mcp, &workspace, &data, &source);
    let manifest_before = manifest_bytes(&data, &fixture.project_id);

    #[derive(Default)]
    struct ProxyState {
        export_response: Option<Value>,
        // The real owner server may close an idle connection shortly after
        // replying while this proxy holds the reply. Keep the client-side
        // conclusion open until the test actually kills the owner, then
        // simulate the lost response/disconnect deterministically.
        owner_killed: bool,
        stop: bool,
    }
    let state = Arc::new((StdMutex::new(ProxyState::default()), std::sync::Condvar::new()));
    let endpoint = service.endpoint.clone();
    let real_socket = endpoint.with_extension("sock.real");
    fs::rename(&endpoint, &real_socket).expect("move owner socket aside");
    let listener = UnixListener::bind(&endpoint).expect("bind proxy socket");
    fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let proxy_state = state.clone();
    let real_for_proxy = real_socket.clone();
    let proxy_thread = thread::spawn(move || {
        fn proxy_conn(
            client: UnixStream,
            real_path: PathBuf,
            state: Arc<(StdMutex<ProxyState>, std::sync::Condvar)>,
        ) {
            let Ok(owner) = UnixStream::connect(&real_path) else {
                return;
            };
            let Ok(client_reader_stream) = client.try_clone() else {
                return;
            };
            let Ok(client_writer_stream) = client.try_clone() else {
                return;
            };
            let Ok(owner_reader_stream) = owner.try_clone() else {
                return;
            };
            let pending = Arc::new(StdMutex::new(std::collections::HashMap::<String, bool>::new()));
            let pending_in = pending.clone();
            let owner_writer = Arc::new(StdMutex::new(owner));
            let in_thread = thread::spawn(move || {
                let mut reader = BufReader::new(client_reader_stream);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    if let Ok(request) = serde_json::from_str::<Value>(line.trim_end())
                        && let Some(id) = request.get("id")
                    {
                        let key = serde_json::to_string(id).unwrap_or_default();
                        let is_export = request["method"] == json!(OWNER_METHOD_TOOL_CALL)
                            && request
                                .pointer("/params/call/action/action")
                                .and_then(Value::as_str)
                                == Some("export");
                        pending_in.lock().unwrap().insert(key, is_export);
                    }
                    let Ok(mut writer) = owner_writer.lock() else { break };
                    if writer.write_all(line.as_bytes()).is_err() || writer.flush().is_err() {
                        break;
                    }
                }
            });
            let mut owner_reader = BufReader::new(owner_reader_stream);
            let mut response_line = String::new();
            loop {
                response_line.clear();
                match owner_reader.read_line(&mut response_line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let is_export = serde_json::from_str::<Value>(response_line.trim_end())
                    .ok()
                    .and_then(|response| response.get("id").cloned())
                    .and_then(|id| pending.lock().unwrap().remove(&serde_json::to_string(&id).unwrap_or_default()))
                    .unwrap_or(false);
                if is_export {
                    if let Ok(response) = serde_json::from_str::<Value>(response_line.trim_end()) {
                        let mut guard = state.0.lock().unwrap();
                        guard.export_response = Some(response);
                        state.1.notify_all();
                    }
                    // Hold the response until the downstream owner connection
                    // closes (owner killed), then close the client connection.
                    continue;
                }
                let mut writer = client_writer_stream.try_clone().unwrap_or_else(|_| {
                    client_writer_stream.try_clone().unwrap()
                });
                if writer.write_all(response_line.as_bytes()).is_err() || writer.flush().is_err() {
                    break;
                }
            }
            {
                let mut guard = state.0.lock().unwrap();
                while !guard.owner_killed && !guard.stop {
                    guard = state.1.wait(guard).unwrap();
                }
            }
            let _ = client_writer_stream.shutdown(Shutdown::Both);
            let _ = in_thread.join();
        }
        let mut conns = Vec::new();
        while !proxy_state.0.lock().unwrap().stop {
            match accept_blocking_stream(&listener) {
                Ok(stream) => {
                    let state = proxy_state.clone();
                    let real_path = real_for_proxy.clone();
                    conns.push(thread::spawn(move || proxy_conn(stream, real_path, state)));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        for conn in conns {
            let _ = conn.join();
        }
    });

    let export_input = json!({
        "format": "srt",
        "version": fixture.v1_id,
        "path": "deliv/report.srt"
    });
    let submitted = mcp
        .project_task(&fixture.folder, "export", Some(export_input), true)
        .expect_ok("submit export job")
        .0;
    let job_id = submitted["job_id"].as_str().unwrap().to_string();
    let response_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if state.0.lock().unwrap().export_response.is_some() {
            break;
        }
        assert!(Instant::now() < response_deadline, "export response was not published");
        thread::sleep(Duration::from_millis(5));
    }
    let target = workspace.join("deliv").join("report.srt");
    assert!(target.is_file(), "export must have published before kill");
    let bytes_before_kill = fs::read(&target).expect("read published export");
    assert_eq!(manifest_bytes(&data, &fixture.project_id), manifest_before);

    let cancel_payload = mcp
        .tool_call("job_cancel", json!({"job_id": job_id}))
        .expect_ok("job_cancel after export published but response held")
        .0;
    assert_eq!(cancel_payload["state"], json!("running"), "{cancel_payload}");
    assert_eq!(cancel_payload["cancel_confirmation"], json!("pending_verification"));

    let stderr = service.force_kill();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
    {
        let mut guard = state.0.lock().unwrap();
        guard.owner_killed = true;
        state.1.notify_all();
    }
    let final_status = poll_job_terminal(&mut mcp, &job_id, Duration::from_secs(25));
    assert_eq!(final_status["state"], json!("completed"), "{final_status}");
    let result = &final_status["result"];
    assert_eq!(result["ok"], json!(true), "{final_status}");
    assert_eq!(result["action"], json!("export"), "{final_status}");
    assert_eq!(result["result"]["version"]["id"], json!(fixture.v1_id));
    assert_eq!(result["result"]["relative_path"], json!("deliv/report.srt"));
    assert_eq!(result["result"]["bytes"], json!(bytes_before_kill.len()));
    assert_eq!(fs::read(&target).expect("export bytes after kill"), bytes_before_kill);
    assert_eq!(manifest_bytes(&data, &fixture.project_id), manifest_before);

    {
        let mut guard = state.0.lock().unwrap();
        guard.stop = true;
        state.1.notify_all();
    }
    let _ = fs::remove_file(&endpoint);
    proxy_thread.join().expect("join proxy");
    let (status, stderr) = mcp.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn owner_recovery_corrupt_ledger_is_authoritative_not_cancelled() {
    let _guard = serial();
    for precommit in [false, true] {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("media");
        fs::create_dir_all(&workspace).unwrap();
        let source = temp.path().join("source.mp4");
        make_source_video(&source);
        let data = temp.path().join("data");
        let service = RealService::start(&data, &[]);
        let mut mcp = McpClient::spawn(&data);
        mcp.initialize();
        let fixture = create_v1_with_caption(&mut mcp, &workspace, &data, &source);
        let edit_input = apply_edit_input(
            &fixture.project_id,
            "r3-corrupt-edit",
            json!(fixture.v1_id),
            json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
            "none",
            true,
        );
        if precommit {
            let pre = mcp
                .project_task(&fixture.folder, "apply_edit", Some(edit_input.clone()), false)
                .expect_ok("precommit v2 before corrupting ledger")
                .0;
            assert_eq!(pre["commit"]["revision_number"], json!(2));
        }
        let manifest_before = manifest_bytes(&data, &fixture.project_id);
        let commits = data
            .join("projects")
            .join(&fixture.project_id)
            .join("commits.json");
        assert!(commits.is_file(), "commit ledger exists after v1/v2");
        fs::write(&commits, b"{corrupt-json").expect("corrupt commit ledger");

        let canonical_data = fs::canonicalize(&data).expect("canonical data");
        let endpoint = service.endpoint.clone();
        let real_socket = endpoint.with_extension("sock.real");
        fs::rename(&endpoint, &real_socket).expect("move owner socket aside");
        let listener = UnixListener::bind(&endpoint).expect("bind fake owner");
        fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600)).unwrap();
        listener.set_nonblocking(true).unwrap();

        #[derive(Default)]
        struct FakeState {
            tool_seen: bool,
            cancel_seen: bool,
            stop: bool,
        }
        let state = Arc::new((StdMutex::new(FakeState::default()), std::sync::Condvar::new()));
        let fake_data_dir = canonical_data.clone();
        let fake_state = state.clone();
        let fake_thread = thread::spawn(move || {
            let handler_state = fake_state.clone();
            let handler = Arc::new(move |stream: UnixStream, conn_state: Arc<(StdMutex<FakeState>, std::sync::Condvar)>| {
                let mut stream = stream;
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => return,
                        Ok(_) => {}
                    }
                    let Ok(request) = serde_json::from_str::<Value>(line.trim_end()) else {
                        return;
                    };
                    let id = request["id"].clone();
                    let response = match request["method"].as_str().unwrap_or("") {
                        "owner.ping" => json!({
                            "id": id,
                            "ok": true,
                            "result": {
                                "protocol_version": OWNER_PROTOCOL_VERSION,
                                "service_pid": std::process::id(),
                                "instance_id": "fake-corrupt",
                                "data_dir": fake_data_dir,
                                "read_only": true,
                            }
                        }),
                        "request.begin" => json!({"id": id, "ok": true, "result": {"armed": true}}),
                        "request.cancel" => {
                            let mut guard = conn_state.0.lock().unwrap();
                            guard.cancel_seen = true;
                            conn_state.1.notify_all();
                            json!({"id": id, "ok": true, "result": {"cancelled": true}})
                        }
                        "tool.call" => {
                            let mut guard = conn_state.0.lock().unwrap();
                            guard.tool_seen = true;
                            conn_state.1.notify_all();
                            while !guard.cancel_seen && !guard.stop {
                                guard = conn_state.1.wait(guard).unwrap();
                            }
                            if guard.stop {
                                return;
                            }
                            drop(guard);
                            drop(stream);
                            return;
                        }
                        _ => json!({
                            "id": id,
                            "ok": false,
                            "error": {"code": "unknown_method", "message": "unknown"}
                        }),
                    };
                    let text = format!("{}\n", response);
                    if stream.write_all(text.as_bytes()).is_err() || stream.flush().is_err() {
                        return;
                    }
                }
            });
            let mut conns = Vec::new();
            while !handler_state.0.lock().unwrap().stop {
                match accept_blocking_stream(&listener) {
                    Ok(stream) => {
                        let state = handler_state.clone();
                        let handler = handler.clone();
                        conns.push(thread::spawn(move || handler(stream, state)));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            for conn in conns {
                let _ = conn.join();
            }
        });

        let submitted = mcp
            .project_task(
                &fixture.folder,
                "apply_edit",
                Some(edit_input),
                true,
            )
            .expect_ok("submit corrupt-ledger recovery job")
            .0;
        let job_id = submitted["job_id"].as_str().unwrap().to_string();
        wait_until(
            Duration::from_secs(10),
            "fake owner received tool.call",
            || state.0.lock().unwrap().tool_seen,
        );
        let cancel_payload = mcp
            .tool_call("job_cancel", json!({"job_id": job_id}))
            .expect_ok("job_cancel corrupt-ledger recovery job")
            .0;
        assert_eq!(cancel_payload["state"], json!("running"), "{cancel_payload}");
        assert_eq!(
            cancel_payload["cancel_confirmation"],
            json!("pending_verification")
        );
        let stderr = service.force_kill();
        assert!(!stderr.contains("panic"), "service stderr: {stderr}");
        let final_status = poll_job_terminal(&mut mcp, &job_id, Duration::from_secs(20));
        assert_eq!(
            final_status["state"],
            json!("completed"),
            "precommit={precommit}: {final_status}"
        );
        assert_eq!(final_status["result"]["ok"], json!(false), "{final_status}");
        assert_eq!(
            final_status["result"]["error"]["code"],
            json!("corrupt_ledger"),
            "precommit={precommit}: {final_status}"
        );
        assert_ne!(final_status["state"], json!("cancelled"));
        assert_eq!(manifest_bytes(&data, &fixture.project_id), manifest_before);

        {
            let mut guard = state.0.lock().unwrap();
            guard.stop = true;
            state.1.notify_all();
        }
        let _ = fs::remove_file(&endpoint);
        let _ = fs::rename(&real_socket, &endpoint);
        fake_thread.join().expect("join fake owner");
        let (status, stderr) = mcp.wait_exit(Duration::from_secs(10));
        assert!(status.success(), "{stderr}");
        assert!(stderr.is_empty(), "{stderr}");
    }
}

#[test]
fn owner_recovery_locked_replay_keeps_commit_and_error() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let service = RealService::start(&data, &[]);
    let mut mcp = McpClient::spawn(&data);
    mcp.initialize();
    let fixture = create_v1_with_caption(&mut mcp, &workspace, &data, &source);
    let v1_input = json!({
        "project_id": fixture.project_id,
        "request_id": "b08-v1",
        "expected_revision": null,
        "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 50}],
        "caption_ops": [{"op": "add", "start_frame": 10, "end_frame": 20, "text": "原字幕"}],
        "proof": "none",
        "compact": true
    });
    let credential = mcp
        .project_task(&fixture.folder, "apply_edit", Some(v1_input.clone()), false)
        .expect_ok("lookup seed credential")
        .0["commit"]
        .clone();
    assert_eq!(credential["committed"], json!(true));
    let manifest_before = manifest_bytes(&data, &fixture.project_id);

    let canonical_data = fs::canonicalize(&data).expect("canonical data");
    let endpoint = service.endpoint.clone();
    let real_socket = endpoint.with_extension("sock.real");
    fs::rename(&endpoint, &real_socket).expect("move owner socket aside");
    let listener = UnixListener::bind(&endpoint).expect("bind fake owner");
    fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();

    #[derive(Default)]
    struct FakeState {
        tool_seen: bool,
        cancel_seen: bool,
        stop: bool,
    }
    let state = Arc::new((StdMutex::new(FakeState::default()), std::sync::Condvar::new()));
    let fake_data_dir = canonical_data.clone();
    let fake_credential = credential.clone();
    let fake_state = state.clone();
    let fake_thread = thread::spawn(move || {
        let handler_state = fake_state.clone();
        let handler = Arc::new(move |stream: UnixStream, conn_state: Arc<(StdMutex<FakeState>, std::sync::Condvar)>| {
            let mut stream = stream;
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                let Ok(request) = serde_json::from_str::<Value>(line.trim_end()) else {
                    return;
                };
                let id = request["id"].clone();
                let response = match request["method"].as_str().unwrap_or("") {
                    "owner.ping" => json!({
                        "id": id,
                        "ok": true,
                        "result": {
                            "protocol_version": OWNER_PROTOCOL_VERSION,
                            "service_pid": std::process::id(),
                            "instance_id": "fake-locked-replay",
                            "data_dir": fake_data_dir,
                            "read_only": true,
                        }
                    }),
                    "request.begin" => json!({"id": id, "ok": true, "result": {"armed": true}}),
                    "request.cancel" => {
                        let mut guard = conn_state.0.lock().unwrap();
                        guard.cancel_seen = true;
                        conn_state.1.notify_all();
                        json!({"id": id, "ok": true, "result": {"cancelled": true}})
                    }
                    "edit.lookup" => json!({
                        "id": id,
                        "ok": true,
                        "result": {"credential": fake_credential}
                    }),
                    "tool.call" => {
                        let mut guard = conn_state.0.lock().unwrap();
                        guard.tool_seen = true;
                        conn_state.1.notify_all();
                        while !guard.cancel_seen && !guard.stop {
                            guard = conn_state.1.wait(guard).unwrap();
                        }
                        if guard.stop {
                            return;
                        }
                        drop(guard);
                        drop(stream);
                        return;
                    }
                    _ => json!({
                        "id": id,
                        "ok": false,
                        "error": {"code": "unknown_method", "message": "unknown"}
                    }),
                };
                let text = format!("{}\n", response);
                if stream.write_all(text.as_bytes()).is_err() || stream.flush().is_err() {
                    return;
                }
            }
        });
        let mut conns = Vec::new();
        while !handler_state.0.lock().unwrap().stop {
            match accept_blocking_stream(&listener) {
                Ok(stream) => {
                    let state = handler_state.clone();
                    let handler = handler.clone();
                    conns.push(thread::spawn(move || handler(stream, state)));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        for conn in conns {
            let _ = conn.join();
        }
    });

    let submitted = mcp
        .project_task(&fixture.folder, "apply_edit", Some(v1_input), true)
        .expect_ok("submit locked-replay recovery job")
        .0;
    let job_id = submitted["job_id"].as_str().unwrap().to_string();
    wait_until(
        Duration::from_secs(10),
        "fake owner received tool.call",
        || state.0.lock().unwrap().tool_seen,
    );
    let cancel_payload = mcp
        .tool_call("job_cancel", json!({"job_id": job_id}))
        .expect_ok("job_cancel locked-replay recovery job")
        .0;
    assert!(
        matches!(
            cancel_payload["state"].as_str(),
            Some("running" | "completed")
        ),
        "{cancel_payload}"
    );
    let final_status = poll_job_terminal(&mut mcp, &job_id, Duration::from_secs(20));
    assert_eq!(final_status["state"], json!("completed"), "{final_status}");
    assert_eq!(final_status["result"]["ok"], json!(false), "{final_status}");
    assert_eq!(
        final_status["result"]["error"]["code"],
        json!("store_locked"),
        "{final_status}"
    );
    assert_eq!(
        final_status["result"]["commit"]["committed"],
        json!(true),
        "{final_status}"
    );
    assert_eq!(
        final_status["result"]["commit"]["revision_id"],
        credential["revision_id"],
        "{final_status}"
    );
    assert_eq!(manifest_bytes(&data, &fixture.project_id), manifest_before);

    {
        let mut guard = state.0.lock().unwrap();
        guard.stop = true;
        state.1.notify_all();
    }
    let _ = fs::remove_file(&endpoint);
    let _ = fs::rename(&real_socket, &endpoint);
    fake_thread.join().expect("join fake owner");
    let stderr = service.stop_graceful();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
    let (status, stderr) = mcp.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn owner_export_recovery_rejects_preexisting_output_and_prefailure() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let service = RealService::start(&data, &[]);
    let mut mcp = McpClient::spawn(&data);
    mcp.initialize();
    let fixture = create_v1_with_caption(&mut mcp, &workspace, &data, &source);
    let manifest_before = manifest_bytes(&data, &fixture.project_id);
    let export_input = json!({
        "format": "srt",
        "version": fixture.v1_id,
        "path": "deliv/report.srt",
        "overwrite": false
    });
    let first = mcp
        .project_task(&fixture.folder, "export", Some(export_input.clone()), true)
        .expect_ok("first export job")
        .0;
    let first_id = first["job_id"].as_str().unwrap().to_string();
    let first_status = poll_job_terminal(&mut mcp, &first_id, Duration::from_secs(20));
    assert_eq!(first_status["state"], json!("completed"), "{first_status}");
    let target = workspace.join("deliv").join("report.srt");
    let ledger = data
        .join("projects")
        .join(&fixture.project_id)
        .join("export_ledger.json");
    let target_bytes = fs::read(&target).expect("first export bytes");
    let ledger_bytes = fs::read(&ledger).expect("first ledger bytes");
    let project_dir = data.join("projects").join(&fixture.project_id);
    let marker_count = || {
        fs::read_dir(&project_dir)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".export-attempt-")
            })
            .count()
    };
    assert_eq!(marker_count(), 1, "published attempt marker recorded");

    // Real owner rejects the pre-existing target before creating a new
    // attempt marker or altering the old export/ledger.
    let rejected = mcp
        .project_task(&fixture.folder, "export", Some(export_input.clone()), true)
        .expect_ok("submit pre-existing output export job")
        .0;
    let rejected_id = rejected["job_id"].as_str().unwrap().to_string();
    let rejected_status = poll_job_terminal(&mut mcp, &rejected_id, Duration::from_secs(20));
    assert_eq!(rejected_status["state"], json!("failed"), "{rejected_status}");
    assert_eq!(
        rejected_status["error"]["code"],
        json!("output_exists"),
        "{rejected_status}"
    );
    assert_eq!(fs::read(&target).unwrap(), target_bytes);
    assert_eq!(fs::read(&ledger).unwrap(), ledger_bytes);
    assert_eq!(manifest_bytes(&data, &fixture.project_id), manifest_before);
    assert_eq!(marker_count(), 1, "pre-publish failure leaves no new attempt marker");

    // Cancel+disconnect of a second overwrite=false request must not treat the
    // earlier successful export/ledger as this attempt's publication.
    let canonical_data = fs::canonicalize(&data).expect("canonical data");
    let endpoint = service.endpoint.clone();
    let real_socket = endpoint.with_extension("sock.real");
    fs::rename(&endpoint, &real_socket).expect("move owner socket aside");
    let listener = UnixListener::bind(&endpoint).expect("bind fake owner");
    fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();

    #[derive(Default)]
    struct FakeState {
        prepare_seen: bool,
        tool_seen: bool,
        cancel_seen: bool,
        stop: bool,
    }
    let state = Arc::new((StdMutex::new(FakeState::default()), std::sync::Condvar::new()));
    let fake_data_dir = canonical_data.clone();
    let fake_state = state.clone();
    let fake_thread = thread::spawn(move || {
        let handler_state = fake_state.clone();
        let handler = Arc::new(move |stream: UnixStream, conn_state: Arc<(StdMutex<FakeState>, std::sync::Condvar)>| {
            let mut stream = stream;
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                let Ok(request) = serde_json::from_str::<Value>(line.trim_end()) else {
                    return;
                };
                let id = request["id"].clone();
                let response = match request["method"].as_str().unwrap_or("") {
                    "owner.ping" => json!({
                        "id": id,
                        "ok": true,
                        "result": {
                            "protocol_version": OWNER_PROTOCOL_VERSION,
                            "service_pid": std::process::id(),
                            "instance_id": "fake-export-false",
                            "data_dir": fake_data_dir,
                            "read_only": true,
                        }
                    }),
                    "request.begin" => json!({"id": id, "ok": true, "result": {"armed": true}}),
                    "request.cancel" => {
                        let mut guard = conn_state.0.lock().unwrap();
                        guard.cancel_seen = true;
                        conn_state.1.notify_all();
                        json!({"id": id, "ok": true, "result": {"cancelled": true}})
                    }
                    "tool.prepare" => {
                        let mut guard = conn_state.0.lock().unwrap();
                        guard.prepare_seen = true;
                        conn_state.1.notify_all();
                        drop(guard);
                        json!({
                            "id": id,
                            "ok": true,
                            "result": {"status": "ok", "call": request["params"]["call"].clone()}
                        })
                    }
                    "tool.call" => {
                        let mut guard = conn_state.0.lock().unwrap();
                        guard.tool_seen = true;
                        conn_state.1.notify_all();
                        while !guard.cancel_seen && !guard.stop {
                            guard = conn_state.1.wait(guard).unwrap();
                        }
                        if guard.stop {
                            return;
                        }
                        drop(guard);
                        drop(stream);
                        return;
                    }
                    _ => json!({
                        "id": id,
                        "ok": false,
                        "error": {"code": "unknown_method", "message": "unknown"}
                    }),
                };
                let text = format!("{}\n", response);
                if stream.write_all(text.as_bytes()).is_err() || stream.flush().is_err() {
                    return;
                }
            }
        });
        let mut conns = Vec::new();
        while !handler_state.0.lock().unwrap().stop {
            match accept_blocking_stream(&listener) {
                Ok(stream) => {
                    let state = handler_state.clone();
                    let handler = handler.clone();
                    conns.push(thread::spawn(move || handler(stream, state)));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        for conn in conns {
            let _ = conn.join();
        }
    });

    let submitted = mcp
        .project_task(&fixture.folder, "export", Some(export_input), true)
        .expect_ok("submit cancelled pre-existing output export")
        .0;
    let job_id = submitted["job_id"].as_str().unwrap().to_string();
    wait_until(
        Duration::from_secs(10),
        "fake owner saw prepare and tool.call",
        || {
            let guard = state.0.lock().unwrap();
            guard.prepare_seen && guard.tool_seen
        },
    );
    let cancel_payload = mcp
        .tool_call("job_cancel", json!({"job_id": job_id}))
        .expect_ok("job_cancel pre-existing output export")
        .0;
    assert_eq!(cancel_payload["state"], json!("running"), "{cancel_payload}");
    assert_eq!(
        cancel_payload["cancel_confirmation"],
        json!("pending_verification")
    );
    let stderr = service.force_kill();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
    let final_status = poll_job_terminal(&mut mcp, &job_id, Duration::from_secs(20));
    assert_eq!(final_status["state"], json!("cancelled"), "{final_status}");
    assert_eq!(final_status["result"], Value::Null);
    assert_eq!(fs::read(&target).unwrap(), target_bytes);
    assert_eq!(fs::read(&ledger).unwrap(), ledger_bytes);
    assert_eq!(manifest_bytes(&data, &fixture.project_id), manifest_before);
    assert_eq!(marker_count(), 1, "cancelled attempt creates no published marker");

    {
        let mut guard = state.0.lock().unwrap();
        guard.stop = true;
        state.1.notify_all();
    }
    let _ = fs::remove_file(&endpoint);
    let _ = fs::rename(&real_socket, &endpoint);
    fake_thread.join().expect("join fake owner");
    let (status, stderr) = mcp.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn owner_export_recovery_overwrite_true_uses_exact_new_attempt() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let service = RealService::start(&data, &[]);
    let mut mcp = McpClient::spawn(&data);
    mcp.initialize();
    let fixture = create_v1_with_caption(&mut mcp, &workspace, &data, &source);
    let target = workspace.join("deliv").join("report.srt");
    let old_export = mcp
        .project_task(
            &fixture.folder,
            "export",
            Some(json!({
                "format": "srt",
                "version": fixture.v1_id,
                "path": "deliv/report.srt"
            })),
            true,
        )
        .expect_ok("old export job")
        .0;
    let old_id = old_export["job_id"].as_str().unwrap().to_string();
    assert_eq!(
        poll_job_terminal(&mut mcp, &old_id, Duration::from_secs(20))["state"],
        json!("completed")
    );
    let old_bytes = fs::read(&target).unwrap();
    assert!(!old_bytes.is_empty());
    let v2_input = apply_edit_input(
        &fixture.project_id,
        "r3-overwrite-v2",
        json!(fixture.v1_id),
        json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
        "none",
        true,
    );
    let v2 = mcp
        .project_task(&fixture.folder, "apply_edit", Some(v2_input), false)
        .expect_ok("create v2 for overwrite recovery")
        .0;
    let v2_id = v2["commit"]["revision_id"].as_str().unwrap().to_string();
    assert_ne!(v2_id, fixture.v1_id);
    let manifest_before = manifest_bytes(&data, &fixture.project_id);

    // Proxy forwards to the real owner but holds the overwrite=true export
    // reply until after owner death, then closes the client connection.
    #[derive(Default)]
    struct ProxyState {
        export_response: Option<Value>,
        close_client: bool,
        stop: bool,
    }
    let state = Arc::new((StdMutex::new(ProxyState::default()), std::sync::Condvar::new()));
    let endpoint = service.endpoint.clone();
    let real_socket = endpoint.with_extension("sock.real");
    fs::rename(&endpoint, &real_socket).expect("move owner socket aside");
    let listener = UnixListener::bind(&endpoint).expect("bind proxy socket");
    fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let proxy_state = state.clone();
    let real_for_proxy = real_socket.clone();
    let proxy_thread = thread::spawn(move || {
        fn proxy_conn(
            client: UnixStream,
            real_path: PathBuf,
            state: Arc<(StdMutex<ProxyState>, std::sync::Condvar)>,
        ) {
            let Ok(owner) = UnixStream::connect(&real_path) else {
                return;
            };
            let Ok(client_reader_stream) = client.try_clone() else { return };
            let Ok(client_writer_stream) = client.try_clone() else { return };
            let Ok(owner_reader_stream) = owner.try_clone() else { return };
            let pending = Arc::new(StdMutex::new(std::collections::HashMap::<String, bool>::new()));
            let pending_in = pending.clone();
            let owner_writer = Arc::new(StdMutex::new(owner));
            let in_thread = thread::spawn(move || {
                let mut reader = BufReader::new(client_reader_stream);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    if let Ok(request) = serde_json::from_str::<Value>(line.trim_end())
                        && let Some(id) = request.get("id")
                    {
                        let key = serde_json::to_string(id).unwrap_or_default();
                        let is_export = request["method"] == json!(OWNER_METHOD_TOOL_CALL)
                            && request
                                .pointer("/params/call/action/action")
                                .and_then(Value::as_str)
                                == Some("export");
                        pending_in.lock().unwrap().insert(key, is_export);
                    }
                    let Ok(mut writer) = owner_writer.lock() else { break };
                    if writer.write_all(line.as_bytes()).is_err() || writer.flush().is_err() {
                        break;
                    }
                }
            });
            let mut owner_reader = BufReader::new(owner_reader_stream);
            let mut response_line = String::new();
            let mut held = false;
            loop {
                response_line.clear();
                match owner_reader.read_line(&mut response_line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let is_export = serde_json::from_str::<Value>(response_line.trim_end())
                    .ok()
                    .and_then(|response| response.get("id").cloned())
                    .and_then(|id| {
                        pending
                            .lock()
                            .unwrap()
                            .remove(&serde_json::to_string(&id).unwrap_or_default())
                    })
                    .unwrap_or(false);
                if is_export {
                    if let Ok(response) = serde_json::from_str::<Value>(response_line.trim_end()) {
                        let mut guard = state.0.lock().unwrap();
                        guard.export_response = Some(response);
                        state.1.notify_all();
                    }
                    held = true;
                    break;
                }
                let mut writer = client_writer_stream.try_clone().unwrap_or_else(|_| {
                    client_writer_stream.try_clone().unwrap()
                });
                if writer.write_all(response_line.as_bytes()).is_err() || writer.flush().is_err() {
                    break;
                }
            }
            if held {
                let mut guard = state.0.lock().unwrap();
                while !guard.close_client && !guard.stop {
                    guard = state.1.wait(guard).unwrap();
                }
            }
            let _ = client_writer_stream.shutdown(Shutdown::Both);
            let _ = in_thread.join();
        }
        let mut conns = Vec::new();
        while !proxy_state.0.lock().unwrap().stop {
            match accept_blocking_stream(&listener) {
                Ok(stream) => {
                    let state = proxy_state.clone();
                    let real_path = real_for_proxy.clone();
                    conns.push(thread::spawn(move || proxy_conn(stream, real_path, state)));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        for conn in conns {
            let _ = conn.join();
        }
    });

    let submitted = mcp
        .project_task(
            &fixture.folder,
            "export",
            Some(json!({
                "format": "srt",
                "version": v2_id,
                "path": "deliv/report.srt",
                "overwrite": true
            })),
            true,
        )
        .expect_ok("submit overwrite export job")
        .0;
    let job_id = submitted["job_id"].as_str().unwrap().to_string();
    wait_until(
        Duration::from_secs(20),
        "proxy received overwrite export reply",
        || state.0.lock().unwrap().export_response.is_some(),
    );
    let new_bytes = fs::read(&target).expect("overwritten export bytes");
    assert_ne!(new_bytes, old_bytes, "overwrite must publish new version content");
    let cancel_payload = mcp
        .tool_call("job_cancel", json!({"job_id": job_id}))
        .expect_ok("job_cancel overwrite export")
        .0;
    assert_eq!(cancel_payload["state"], json!("running"), "{cancel_payload}");
    let recovery_started = Instant::now();
    {
        let mut guard = state.0.lock().unwrap();
        guard.close_client = true;
        state.1.notify_all();
    }
    let final_status = poll_job_terminal(&mut mcp, &job_id, Duration::from_secs(25));
    assert!(
        recovery_started.elapsed() < Duration::from_secs(5),
        "owner-alive published export recovery must not wait 60s: {:?}",
        recovery_started.elapsed()
    );
    assert_eq!(final_status["state"], json!("completed"), "{final_status}");
    let result = &final_status["result"];
    assert_eq!(result["ok"], json!(true), "{final_status}");
    assert_eq!(result["action"], json!("export"), "{final_status}");
    assert_eq!(result["result"]["version"]["id"], json!(v2_id), "{final_status}");
    assert_eq!(result["result"]["bytes"], json!(new_bytes.len()));
    assert_eq!(fs::read(&target).unwrap(), new_bytes);
    assert_eq!(manifest_bytes(&data, &fixture.project_id), manifest_before);
    let mut owner = OwnerClient::connect(&data).expect("owner still alive after recovery");
    assert_eq!(owner.ping().expect("owner ping after recovery").service_pid, service.pid());

    {
        let mut guard = state.0.lock().unwrap();
        guard.stop = true;
        state.1.notify_all();
    }
    let _ = fs::remove_file(&endpoint);
    let _ = fs::rename(&real_socket, &endpoint);
    proxy_thread.join().expect("join proxy");
    let stderr = service.stop_graceful();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
    let (status, stderr) = mcp.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn owner_public_success_responses_strip_internal_retrieval_marker() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let service = RealService::start(&data, &[]);
    let mut mcp = McpClient::spawn(&data);
    mcp.initialize();
    let fixture = create_v1_with_caption(&mut mcp, &workspace, &data, &source);

    let assert_public = |payload: &Value, content: &[Value], label: &str, expect_image: bool| {
        assert!(
            payload.get("retrieval_request").is_none(),
            "{label}: internal marker leaked: {payload}"
        );
        let text = serde_json::to_string(payload).unwrap();
        assert!(
            !text.contains("retrieval_request"),
            "{label}: serialized payload contains internal marker: {text}"
        );
        if expect_image {
            assert!(
                content.iter().any(|block| block["type"] == json!("image")),
                "{label}: expected image block in normal response: {content:?}"
            );
            assert!(
                payload.get("images_omitted").is_none(),
                "{label}: normal response must not be marked omitted: {payload}"
            );
        }
    };

    for compact in [false, true] {
        let (timeline, content) = mcp
            .project_task(
                &fixture.folder,
                "view_frames",
                Some(json!({
                    "target": "timeline",
                    "id": fixture.v1_id,
                    "frames": [0],
                    "compact": compact
                })),
                false,
            )
            .expect_ok("normal owner timeline view_frames");
        assert_public(&timeline, &content, "owner timeline", true);
        let (source_view, content) = mcp
            .project_task(
                &fixture.folder,
                "view_frames",
                Some(json!({
                    "target": "source",
                    "id": "a1",
                    "frames": [0],
                    "compact": compact
                })),
                false,
            )
            .expect_ok("normal owner source view_frames");
        assert_public(&source_view, &content, "owner source", true);
    }

    let (proof, content) = mcp
        .project_task(
            &fixture.folder,
            "apply_edit",
            Some(apply_edit_input(
                &fixture.project_id,
                "r3-public-proof",
                json!(fixture.v1_id),
                json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
                "changed",
                true,
            )),
            false,
        )
        .expect_ok("normal owner proof response");
    assert_public(&proof, &content, "owner apply_edit proof", false);
    assert!(
        !serde_json::to_string(&proof).unwrap().contains("retrieval_request"),
        "owner proof leaked marker: {proof}"
    );

    let stderr = service.stop_graceful();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
    // Standalone mode uses the same public server shaping and must not leak
    // the internal marker either.
    let (standalone_timeline, content) = mcp
        .project_task(
            &fixture.folder,
            "view_frames",
            Some(json!({
                "target": "timeline",
                "id": fixture.v1_id,
                "frames": [0],
                "compact": true
            })),
            false,
        )
        .expect_ok("standalone timeline view_frames");
    assert_public(&standalone_timeline, &content, "standalone timeline", true);
    let (standalone_source, content) = mcp
        .project_task(
            &fixture.folder,
            "view_frames",
            Some(json!({
                "target": "source",
                "id": "a1",
                "frames": [0],
                "compact": false
            })),
            false,
        )
        .expect_ok("standalone source view_frames");
    assert_public(&standalone_source, &content, "standalone source", true);
    let (status, stderr) = mcp.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn owner_begin_registry_is_bounded_expires_and_cleans_up() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let data = temp.path().join("data");
    let app = make_in_process_app(&data);
    let config = OwnerConfig {
        request_begin_ttl: Duration::from_secs(30),
        ..OwnerConfig::default()
    };
    let server = OwnerServer::start_with_config(app.clone(), config).expect("start bounded owner");
    let mut client = OwnerClient::connect(&data).expect("connect owner");
    client.set_timeout(Duration::from_secs(10)).expect("timeout");
    let fd_before = fs::read_dir("/proc/self/fd")
        .map(|entries| entries.count())
        .unwrap_or(0);
    let rss_before = fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| {
            text.lines()
                .find(|line| line.starts_with("VmRSS:"))
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|value| value.parse::<usize>().ok())
        })
        .unwrap_or(0);
    let mut accepted = 0usize;
    let mut busy = 0usize;
    for index in 0..5000 {
        match client.begin_request(&format!("leak-begin-{index}")) {
            Ok(()) => accepted += 1,
            Err(OwnerError::Remote(rpc)) if rpc.code == "owner_busy" => busy += 1,
            Err(other) => panic!("unexpected begin result at {index}: {other}"),
        }
    }
    assert_eq!(accepted, OWNER_MAX_ACTIVE_REQUESTS);
    assert_eq!(busy, 5000 - OWNER_MAX_ACTIVE_REQUESTS);
    match client.begin_request("leak-begin-0") {
        Err(OwnerError::Remote(rpc)) => assert_eq!(rpc.code, "request_conflict"),
        other => panic!("active begin duplicate must conflict: {other:?}"),
    }
    let fd_after = fs::read_dir("/proc/self/fd")
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert!(
        fd_after <= fd_before.saturating_add(16),
        "begin burst leaked descriptors: before={fd_before} after={fd_after}"
    );
    let rss_after = fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| {
            text.lines()
                .find(|line| line.starts_with("VmRSS:"))
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|value| value.parse::<usize>().ok())
        })
        .unwrap_or(0);
    assert!(
        rss_after <= rss_before.saturating_add(16 * 1024),
        "begin registry bounded memory exceeded 16 MiB: before_kb={rss_before} after_kb={rss_after}"
    );
    let mut ping = OwnerClient::connect(&data).expect("connect ping");
    ping.set_timeout(Duration::from_secs(2)).expect("ping timeout");
    assert_eq!(ping.ping().expect("ping after burst").service_pid, std::process::id());
    drop(ping);
    drop(client);
    server.shutdown_and_join().expect("shutdown bounded owner");

    // A fresh server with a short unattached-begin TTL verifies disconnect/
    // expiry cleanup and bounded tombstone churn without blocking fresh ids.
    let config = OwnerConfig {
        request_begin_ttl: Duration::from_millis(200),
        ..OwnerConfig::default()
    };
    let server = OwnerServer::start_with_config(app.clone(), config).expect("start ttl owner");
    let mut ttl_client = OwnerClient::connect(&data).expect("connect ttl client");
    ttl_client.begin_request("ttl-reuse").expect("begin ttl id");
    let mut conflict_client = OwnerClient::connect(&data).expect("connect conflict probe");
    match conflict_client.begin_request("ttl-reuse") {
        Err(OwnerError::Remote(rpc)) => assert_eq!(rpc.code, "request_conflict"),
        other => panic!("unattached live begin must conflict: {other:?}"),
    }
    drop(conflict_client);
    let mut tombstone_client = OwnerClient::connect(&data).expect("connect tombstone client");
    for index in 0..300 {
        assert!(
            !tombstone_client
                .cancel_request(&format!("unknown-tombstone-{index}"))
                .expect("unknown cancel"),
            "unknown id must not be cancelled"
        );
    }
    let expiry_started = Instant::now();
    let probe = loop {
        let mut candidate = OwnerClient::connect(&data).expect("connect expiry probe");
        match candidate.begin_request("ttl-reuse") {
            Ok(()) => break candidate,
            Err(OwnerError::Remote(rpc)) if rpc.code == "request_conflict" => {
                assert!(
                    expiry_started.elapsed() < Duration::from_secs(3),
                    "unattached begin entry never expired"
                );
                thread::sleep(Duration::from_millis(20));
            }
            Err(other) => panic!("unexpected expiry probe error: {other}"),
        }
    };
    let mut fresh = OwnerClient::connect(&data).expect("connect fresh id");
    fresh.begin_request("fresh-after-tombstones").expect("fresh begin after tombstone churn");
    assert!(fresh.cancel_request("fresh-after-tombstones").expect("cancel fresh"));
    drop(probe);
    drop(fresh);
    drop(tombstone_client);
    drop(ttl_client);
    server.shutdown_and_join().expect("shutdown ttl owner");
    drop(app);
}

#[test]
fn owner_no_cancel_kill_recovers_commit_and_repairs_preview_state() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let markers = temp.path().join("ffmpeg-markers");
    fs::create_dir_all(&markers).unwrap();
    let wrapper = temp.path().join("ffmpeg-wrapper.sh");
    write_blocking_program_wrapper(&wrapper, &real_ffmpeg());
    let markers_text = markers.to_str().unwrap().to_string();
    let wrapper_text = wrapper.to_str().unwrap().to_string();
    let service = RealService::start(
        &data,
        &[
            ("FFMPEG", wrapper_text.as_str()),
            ("CUTLINE_TEST_BLOCK_DIR", markers_text.as_str()),
        ],
    );
    let mut mcp = McpClient::spawn(&data);
    mcp.initialize();
    let fixture = create_v1_with_caption(&mut mcp, &workspace, &data, &source);
    clear_ready_markers(&markers);
    fs::write(markers.join("block"), b"1").expect("block ffmpeg preview");
    let input = apply_edit_input(
        &fixture.project_id,
        "r3-nocancel-committed-edit",
        json!(fixture.v1_id),
        json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
        "none",
        true,
    );
    let submitted = mcp
        .project_task(&fixture.folder, "apply_edit", Some(input.clone()), true)
        .expect_ok("submit no-cancel committed edit job")
        .0;
    let job_id = submitted["job_id"].as_str().unwrap().to_string();
    let manifest_v2 = wait_manifest_revision_count(&data, &fixture.project_id, 2);
    let v2_id = manifest_v2["revisions"][1]["id"].as_str().unwrap().to_string();
    let preview_pid = wait_marker_pids(&markers, 1, Duration::from_secs(20))[0];
    assert_eq!(manifest_v2["current"], json!(v2_id));

    // No job_cancel: kill the owner directly while post-commit preview blocks.
    let stderr = service.force_kill();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
    let _ = Command::new("kill")
        .args(["-KILL", &preview_pid.to_string()])
        .status();
    let _ = fs::remove_file(markers.join("block"));
    wait_pid_gone(preview_pid, Duration::from_secs(5));

    let final_status = poll_job_terminal(&mut mcp, &job_id, Duration::from_secs(25));
    assert_eq!(final_status["state"], json!("completed"), "{final_status}");
    let result = &final_status["result"];
    assert_eq!(result["commit"]["committed"], json!(true), "{final_status}");
    assert_eq!(result["commit"]["revision_id"], json!(v2_id), "{final_status}");
    assert_eq!(result["commit"]["revision_number"], json!(2), "{final_status}");
    assert_eq!(result["commit"]["replayed"], json!(true), "{final_status}");
    assert_eq!(result["commit"]["preview_state"], json!("failed"), "{final_status}");
    assert_eq!(result["error"]["code"], json!("preview_failed"), "{final_status}");
    let (status, stderr) = mcp.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");

    // Fresh standalone replay returns the real failed preview state, never the
    // stale persisted `generating`; explicit retry then makes it playable.
    let mut replay_client = McpClient::spawn(&data);
    replay_client.initialize();
    let replay_reply = replay_client.project_task(&fixture.folder, "apply_edit", Some(input.clone()), false);
    let replay = match replay_reply {
        Reply::Tool { is_error: true, payload, .. }
            if payload["error"]["code"] == json!("preview_failed") =>
        {
            payload
        }
        other => panic!("expected authoritative preview_failed replay: {other:?}"),
    };
    assert_eq!(replay["commit"]["replayed"], json!(true));
    assert_eq!(replay["commit"]["revision_id"], json!(v2_id));
    assert_eq!(replay["commit"]["preview_state"], json!("failed"));
    assert_eq!(
        read_manifest(&data, &fixture.project_id)["revisions"].as_array().unwrap().len(),
        2
    );
    let preview_query = replay_client.project_task(
        &fixture.folder,
        "preview",
        Some(json!({"version": v2_id})),
        false,
    );
    match preview_query {
        Reply::Tool { is_error: true, payload, .. } => {
            assert!(
                payload["details"]["preview_state"] == json!("failed")
                    || payload["error"]["details"]["preview_state"] == json!("failed"),
                "preview query should report failed, not generating: {payload}"
            );
        }
        other => panic!("preview query after abandoned recovery must be failed: {other:?}"),
    }
    let retried = replay_client
        .project_task(
            &fixture.folder,
            "preview",
            Some(json!({"version": v2_id, "retry": true})),
            false,
        )
        .expect_ok("retry preview after abandoned recovery")
        .0;
    assert_eq!(retried["result"]["preview_status"]["state"], json!("playable"));
    let playable_replay = replay_client
        .project_task(&fixture.folder, "apply_edit", Some(input), false)
        .expect_ok("replay after preview retry")
        .0;
    assert_eq!(playable_replay["commit"]["revision_id"], json!(v2_id));
    assert_eq!(playable_replay["commit"]["replayed"], json!(true));
    assert_eq!(playable_replay["commit"]["preview_state"], json!("playable"));
    let (status, stderr) = replay_client.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");

    // Restart the owner and repeat the same replay; preview remains playable
    // and no third revision appears.
    let restarted = RealService::start(&data, &[]);
    let mut restart_client = McpClient::spawn(&data);
    restart_client.initialize();
    let owner_replay = restart_client
        .project_task(
            &fixture.folder,
            "apply_edit",
            Some(apply_edit_input(
                &fixture.project_id,
                "r3-nocancel-committed-edit",
                json!(fixture.v1_id),
                json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
                "none",
                true,
            )),
            false,
        )
        .expect_ok("owner restart replay after preview recovery")
        .0;
    assert_eq!(owner_replay["commit"]["revision_id"], json!(v2_id));
    assert_eq!(owner_replay["commit"]["replayed"], json!(true));
    assert_eq!(owner_replay["commit"]["preview_state"], json!("playable"));
    assert_eq!(
        read_manifest(&data, &fixture.project_id)["revisions"].as_array().unwrap().len(),
        2
    );
    let (status, stderr) = restart_client.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    let stderr = restarted.stop_graceful();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
}

#[test]
fn owner_no_cancel_kill_uncommitted_edit_is_authoritative_and_retryable() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let service = RealService::start(&data, &[]);
    let mut mcp = McpClient::spawn(&data);
    mcp.initialize();
    let fixture = create_v1_with_caption(&mut mcp, &workspace, &data, &source);
    let manifest_before = manifest_bytes(&data, &fixture.project_id);
    let canonical_data = fs::canonicalize(&data).expect("canonical data");
    let endpoint = service.endpoint.clone();
    let real_socket = endpoint.with_extension("sock.real");
    fs::rename(&endpoint, &real_socket).expect("move owner socket aside");
    let listener = UnixListener::bind(&endpoint).expect("bind fake owner");
    fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();

    #[derive(Default)]
    struct FakeState {
        tool_seen: bool,
        stop: bool,
    }
    let state = Arc::new((StdMutex::new(FakeState::default()), std::sync::Condvar::new()));
    let fake_data_dir = canonical_data.clone();
    let fake_state = state.clone();
    let fake_thread = thread::spawn(move || {
        let handler_state = fake_state.clone();
        let handler = Arc::new(move |stream: UnixStream, conn_state: Arc<(StdMutex<FakeState>, std::sync::Condvar)>| {
            let mut stream = stream;
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                let Ok(request) = serde_json::from_str::<Value>(line.trim_end()) else {
                    return;
                };
                let id = request["id"].clone();
                match request["method"].as_str().unwrap_or("") {
                    "owner.ping" => {
                        let response = json!({
                            "id": id,
                            "ok": true,
                            "result": {
                                "protocol_version": OWNER_PROTOCOL_VERSION,
                                "service_pid": std::process::id(),
                                "instance_id": "fake-nocancel-uncommitted",
                                "data_dir": fake_data_dir,
                                "read_only": true,
                            }
                        });
                        if stream.write_all(format!("{response}\n").as_bytes()).is_err() {
                            return;
                        }
                        let _ = stream.flush();
                    }
                    "request.begin" => {
                        let response = json!({"id": id, "ok": true, "result": {"armed": true}});
                        if stream.write_all(format!("{response}\n").as_bytes()).is_err() {
                            return;
                        }
                        let _ = stream.flush();
                    }
                    "tool.call" => {
                        {
                            let mut guard = conn_state.0.lock().unwrap();
                            guard.tool_seen = true;
                            conn_state.1.notify_all();
                            while !guard.stop {
                                guard = conn_state.1.wait(guard).unwrap();
                            }
                        }
                        drop(stream);
                        return;
                    }
                    _ => {
                        let response = json!({
                            "id": id,
                            "ok": false,
                            "error": {"code": "unknown_method", "message": "unknown"}
                        });
                        if stream.write_all(format!("{response}\n").as_bytes()).is_err() {
                            return;
                        }
                        let _ = stream.flush();
                    }
                }
            }
        });
        let mut conns = Vec::new();
        while !handler_state.0.lock().unwrap().stop {
            match accept_blocking_stream(&listener) {
                Ok(stream) => {
                    let state = handler_state.clone();
                    let handler = handler.clone();
                    conns.push(thread::spawn(move || handler(stream, state)));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        for conn in conns {
            let _ = conn.join();
        }
    });

    let edit_input = apply_edit_input(
        &fixture.project_id,
        "r3-nocancel-uncommitted-edit",
        json!(fixture.v1_id),
        json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
        "none",
        true,
    );
    let submitted = mcp
        .project_task(&fixture.folder, "apply_edit", Some(edit_input.clone()), true)
        .expect_ok("submit no-cancel uncommitted job")
        .0;
    let job_id = submitted["job_id"].as_str().unwrap().to_string();
    wait_until(
        Duration::from_secs(10),
        "fake owner received no-cancel tool.call",
        || state.0.lock().unwrap().tool_seen,
    );
    // Owner socket disconnects without any cancel; the real service still
    // holds Store. Kill it to release the lock so recovery can prove no commit.
    let stderr = service.force_kill();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
    {
        let mut guard = state.0.lock().unwrap();
        guard.stop = true;
        state.1.notify_all();
    }
    let _ = fs::remove_file(&endpoint);
    fake_thread.join().expect("join fake owner");
    let final_status = poll_job_terminal(&mut mcp, &job_id, Duration::from_secs(20));
    assert_eq!(final_status["state"], json!("completed"), "{final_status}");
    let result = &final_status["result"];
    assert_eq!(result["ok"], json!(false), "{final_status}");
    assert_eq!(result["error"]["code"], json!("disconnected"), "{final_status}");
    assert_eq!(result["error"]["retryable"], json!(true), "{final_status}");
    assert_eq!(
        result["error"]["details"]["state"],
        json!("not_committed"),
        "{final_status}"
    );
    assert_ne!(final_status["state"], json!("cancelled"));
    assert_eq!(manifest_bytes(&data, &fixture.project_id), manifest_before);
    let (status, stderr) = mcp.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");

    let mut retry_client = McpClient::spawn(&data);
    retry_client.initialize();
    let retried = retry_client
        .project_task(&fixture.folder, "apply_edit", Some(edit_input), false)
        .expect_ok("retry no-cancel uncommitted edit")
        .0;
    assert_eq!(retried["commit"]["revision_number"], json!(2));
    assert_eq!(
        read_manifest(&data, &fixture.project_id)["revisions"].as_array().unwrap().len(),
        2
    );
    let (status, stderr) = retry_client.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn owner_cancel_race_with_explicit_business_error_is_fast_and_authoritative() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let service = RealService::start(&data, &[]);
    let mut mcp = McpClient::spawn(&data);
    mcp.initialize();
    let fixture = create_v1_with_caption(&mut mcp, &workspace, &data, &source);
    let manifest_before = manifest_bytes(&data, &fixture.project_id);
    let canonical_data = fs::canonicalize(&data).expect("canonical data");
    let endpoint = service.endpoint.clone();
    let real_socket = endpoint.with_extension("sock.real");
    fs::rename(&endpoint, &real_socket).expect("move owner socket aside");
    let listener = UnixListener::bind(&endpoint).expect("bind fake owner");
    fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();

    #[derive(Default)]
    struct FakeState {
        prepare_seen: bool,
        tool_seen: bool,
        cancel_seen: bool,
        stop: bool,
    }
    let state = Arc::new((StdMutex::new(FakeState::default()), std::sync::Condvar::new()));
    let fake_data_dir = canonical_data.clone();
    let fake_state = state.clone();
    let fake_thread = thread::spawn(move || {
        let handler_state = fake_state.clone();
        let handler = Arc::new(move |stream: UnixStream, conn_state: Arc<(StdMutex<FakeState>, std::sync::Condvar)>| {
            let mut stream = stream;
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                let Ok(request) = serde_json::from_str::<Value>(line.trim_end()) else {
                    return;
                };
                let id = request["id"].clone();
                let response = match request["method"].as_str().unwrap_or("") {
                    "owner.ping" => json!({
                        "id": id,
                        "ok": true,
                        "result": {
                            "protocol_version": OWNER_PROTOCOL_VERSION,
                            "service_pid": std::process::id(),
                            "instance_id": "fake-explicit-error",
                            "data_dir": fake_data_dir,
                            "read_only": true,
                        }
                    }),
                    "request.begin" => json!({"id": id, "ok": true, "result": {"armed": true}}),
                    "request.cancel" => {
                        let mut guard = conn_state.0.lock().unwrap();
                        guard.cancel_seen = true;
                        conn_state.1.notify_all();
                        json!({"id": id, "ok": true, "result": {"cancelled": true}})
                    }
                    "tool.prepare" => {
                        let mut guard = conn_state.0.lock().unwrap();
                        guard.prepare_seen = true;
                        conn_state.1.notify_all();
                        drop(guard);
                        json!({
                            "id": id,
                            "ok": true,
                            "result": {"status": "ok", "call": request["params"]["call"].clone()}
                        })
                    }
                    "tool.call" => {
                        {
                            let mut guard = conn_state.0.lock().unwrap();
                            guard.tool_seen = true;
                            conn_state.1.notify_all();
                            while !guard.cancel_seen && !guard.stop {
                                guard = conn_state.1.wait(guard).unwrap();
                            }
                            if guard.stop {
                                return;
                            }
                        }
                        json!({
                            "id": id,
                            "ok": true,
                            "result": {
                                "status": "error",
                                "error": {
                                    "code": "output_exists",
                                    "message": "导出目标已存在；请换一个 path 或显式 overwrite=true",
                                    "retryable": true,
                                    "details": {"phase": "pre_commit"}
                                }
                            }
                        })
                    }
                    _ => json!({
                        "id": id,
                        "ok": false,
                        "error": {"code": "unknown_method", "message": "unknown"}
                    }),
                };
                let text = format!("{}\n", response);
                if stream.write_all(text.as_bytes()).is_err() || stream.flush().is_err() {
                    return;
                }
            }
        });
        let mut conns = Vec::new();
        while !handler_state.0.lock().unwrap().stop {
            match accept_blocking_stream(&listener) {
                Ok(stream) => {
                    let state = handler_state.clone();
                    let handler = handler.clone();
                    conns.push(thread::spawn(move || handler(stream, state)));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        for conn in conns {
            let _ = conn.join();
        }
    });

    let submitted = mcp
        .project_task(
            &fixture.folder,
            "export",
            Some(json!({
                "format": "srt",
                "version": fixture.v1_id,
                "path": "deliv/explicit-error.srt"
            })),
            true,
        )
        .expect_ok("submit explicit business error export")
        .0;
    let job_id = submitted["job_id"].as_str().unwrap().to_string();
    wait_until(
        Duration::from_secs(10),
        "fake owner saw prepare/tool.call",
        || {
            let guard = state.0.lock().unwrap();
            guard.prepare_seen && guard.tool_seen
        },
    );
    let started = Instant::now();
    let cancel_payload = mcp
        .tool_call("job_cancel", json!({"job_id": job_id}))
        .expect_ok("job_cancel explicit business error")
        .0;
    assert_eq!(cancel_payload["state"], json!("completed"), "{cancel_payload}");
    assert_eq!(cancel_payload["result"]["ok"], json!(false), "{cancel_payload}");
    assert_eq!(
        cancel_payload["result"]["error"]["code"],
        json!("output_exists"),
        "{cancel_payload}"
    );
    assert_eq!(
        cancel_payload["result"]["error"]["retryable"],
        json!(true),
        "{cancel_payload}"
    );
    assert_eq!(
        cancel_payload["result"]["error"]["details"]["phase"],
        json!("pre_commit"),
        "{cancel_payload}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "explicit error + cancel must not enter 60s recovery polling"
    );
    assert_eq!(manifest_bytes(&data, &fixture.project_id), manifest_before);

    {
        let mut guard = state.0.lock().unwrap();
        guard.stop = true;
        state.1.notify_all();
    }
    let _ = fs::remove_file(&endpoint);
    let _ = fs::rename(&real_socket, &endpoint);
    fake_thread.join().expect("join fake owner");
    let stderr = service.stop_graceful();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
    let (status, stderr) = mcp.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
}

fn run_owner_sync_export_selector_recovery_case(
    selector: Option<&str>,
    kill_owner: bool,
    overwrite: bool,
    preexisting_export: bool,
    marker_tamper: Option<&str>,
) {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let mut service = Some(RealService::start(&data, &[]));
    let endpoint = service.as_ref().expect("service").endpoint.clone();
    let mut mcp1 = McpClient::spawn(&data);
    mcp1.initialize();
    let mut mcp2 = McpClient::spawn(&data);
    mcp2.initialize();
    let fixture = create_v1_with_caption(&mut mcp1, &workspace, &data, &source);
    let relative = "deliv/sync-current-recovery.srt";
    let target = workspace.join(relative);
    let project_dir = data.join("projects").join(&fixture.project_id);
    if preexisting_export {
        assert!(overwrite, "preexisting case must use overwrite=true");
        let old = mcp1
            .project_task(
                &fixture.folder,
                "export",
                Some(json!({
                    "format": "srt",
                    "version": fixture.v1_id,
                    "path": relative
                })),
                false,
            )
            .expect_ok("pre-existing old export")
            .0;
        assert_eq!(old["result"]["version"]["id"], json!(fixture.v1_id));
        assert!(target.is_file());
    }
    let old_markers: Vec<String> = fs::read_dir(&project_dir)
        .expect("project dir")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".export-attempt-"))
        .collect();

    let real_socket = endpoint.with_extension("sock.real");
    fs::rename(&endpoint, &real_socket).expect("move owner socket aside");
    let listener = UnixListener::bind(&endpoint).expect("bind sync proxy");
    fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();

    #[derive(Default)]
    struct SyncProxyState {
        export_response: bool,
        release: bool,
        stop: bool,
    }
    let state = Arc::new((StdMutex::new(SyncProxyState::default()), std::sync::Condvar::new()));
    let proxy_state = state.clone();
    let real_for_proxy = real_socket.clone();
    let proxy_thread = thread::spawn(move || {
        let accept_state = proxy_state.clone();
        let mut conns = Vec::new();
        while !accept_state.0.lock().unwrap().stop {
            match accept_blocking_stream(&listener) {
                Ok(client) => {
                    let state = accept_state.clone();
                    let real_path = real_for_proxy.clone();
                    conns.push(thread::spawn(move || {
                        let Ok(owner) = UnixStream::connect(&real_path) else {
                            return;
                        };
                        let _ = client.set_read_timeout(Some(Duration::from_millis(50)));
                        let _ = owner.set_read_timeout(Some(Duration::from_millis(50)));
                        let Ok(client_writer) = client.try_clone() else { return };
                        let Ok(mut owner_writer) = owner.try_clone() else { return };
                        let pending = Arc::new(StdMutex::new(BTreeMap::<String, bool>::new()));
                        let pending_in = pending.clone();
                        let state_in = state.clone();
                        let in_thread = thread::spawn(move || {
                            let mut reader = BufReader::new(client);
                            let mut buf = [0u8; 16384];
                            let mut line = Vec::new();
                            loop {
                                if state_in.0.lock().unwrap().stop {
                                    break;
                                }
                                match reader.read(&mut buf) {
                                    Ok(0) => break,
                                    Ok(read) => {
                                        line.extend_from_slice(&buf[..read]);
                                        while let Some(pos) = line.iter().position(|&b| b == b'\n') {
                                            let raw: Vec<u8> = line.drain(..=pos).collect();
                                            if let Ok(request) = serde_json::from_slice::<Value>(&raw) {
                                                let is_export = request["method"] == json!(OWNER_METHOD_TOOL_CALL)
                                                    && request
                                                        .pointer("/params/call/action/action")
                                                        .and_then(Value::as_str)
                                                        == Some("export");
                                                if let Some(id) = request.get("id") {
                                                    pending_in.lock().unwrap().insert(
                                                        serde_json::to_string(id).unwrap_or_default(),
                                                        is_export,
                                                    );
                                                }
                                            }
                                            if owner_writer.write_all(&raw).is_err()
                                                || owner_writer.flush().is_err()
                                            {
                                                return;
                                            }
                                        }
                                    }
                                    Err(error)
                                        if matches!(
                                            error.kind(),
                                            std::io::ErrorKind::WouldBlock
                                                | std::io::ErrorKind::TimedOut
                                                | std::io::ErrorKind::Interrupted
                                        ) => {}
                                    Err(_) => break,
                                }
                            }
                            let _ = owner_writer.shutdown(Shutdown::Write);
                        });
                        let mut held = false;
                        let mut owner_reader = BufReader::new(owner);
                        let mut buf = [0u8; 16384];
                        let mut line: Vec<u8> = Vec::new();
                        'read_owner: loop {
                            if state.0.lock().unwrap().stop {
                                break;
                            }
                            match owner_reader.read(&mut buf) {
                                Ok(0) => break,
                                Ok(read) => {
                                    line.extend_from_slice(&buf[..read]);
                                    while let Some(pos) = line.iter().position(|&b| b == b'\n') {
                                        let raw: Vec<u8> = line.drain(..=pos).collect();
                                        let mut hold = false;
                                        if let Ok(response) = serde_json::from_slice::<Value>(&raw)
                                            && let Some(id) = response.get("id")
                                        {
                                            let key = serde_json::to_string(id).unwrap_or_default();
                                            if pending.lock().unwrap().remove(&key) == Some(true) {
                                                hold = true;
                                            }
                                        }
                                        if hold {
                                            held = true;
                                            let mut guard = state.0.lock().unwrap();
                                            guard.export_response = true;
                                            state.1.notify_all();
                                        } else {
                                            let mut writer = client_writer.try_clone().unwrap_or_else(|_| {
                                                client_writer.try_clone().unwrap()
                                            });
                                            if writer.write_all(&raw).is_err()
                                                || writer.flush().is_err()
                                            {
                                                break 'read_owner;
                                            }
                                        }
                                    }
                                }
                                Err(error)
                                    if matches!(
                                        error.kind(),
                                        std::io::ErrorKind::WouldBlock
                                            | std::io::ErrorKind::TimedOut
                                            | std::io::ErrorKind::Interrupted
                                    ) => {}
                                Err(_) => break,
                            }
                        }
                        if held {
                            let mut guard = state.0.lock().unwrap();
                            while !guard.release && !guard.stop {
                                guard = state.1.wait(guard).unwrap();
                            }
                        }
                        let _ = client_writer.shutdown(Shutdown::Both);
                        let _ = in_thread.join();
                    }));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        {
            let mut guard = accept_state.0.lock().unwrap();
            guard.release = true;
            guard.stop = true;
            accept_state.1.notify_all();
        }
        for conn in conns {
            let _ = conn.join();
        }
    });

    let mut input = json!({"format": "srt", "path": relative});
    if let Some(selector) = selector {
        input["version"] = json!(selector);
    }
    if overwrite {
        input["overwrite"] = json!(true);
    }
    let req_id = mcp1.allocate_id();
    mcp1.send_request(
        req_id,
        "tools/call",
        json!({
            "name": "project_task",
            "arguments": {"folder": fixture.folder, "action": "export", "input": input}
        }),
    );
    wait_until(
        Duration::from_secs(15),
        "proxy observed sync export response",
        || state.0.lock().unwrap().export_response,
    );
    let new_markers: Vec<String> = fs::read_dir(&project_dir)
        .expect("project dir")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| {
            name.starts_with(".export-attempt-") && !old_markers.contains(name)
        })
        .collect();
    assert_eq!(new_markers.len(), 1, "one new attempt marker: {new_markers:?}");
    let marker_path = project_dir.join(&new_markers[0]);
    let marker: Value = serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
    assert_eq!(marker["state"], json!("published"), "{marker}");
    assert_eq!(marker["project_id"], json!(fixture.project_id), "{marker}");
    assert_eq!(marker["format"], json!("srt"), "{marker}");
    assert_eq!(marker["relative_path"], json!(relative), "{marker}");
    assert_eq!(marker["revision_id"], json!(fixture.v1_id), "{marker}");
    assert_eq!(marker["revision_number"], json!(1), "{marker}");
    assert_eq!(marker["bytes"], json!(fs::read(&target).unwrap().len()), "{marker}");
    assert_eq!(marker["sha256"].as_str().map(str::len), Some(64), "{marker}");
    assert!(marker["operation_id"].as_str().is_some_and(|op| !op.is_empty()));
    let target_bytes_v1 = fs::read(&target).expect("published target bytes");
    let ledger_path = project_dir.join("export_ledger.json");
    let baseline_ledger = fs::read(&ledger_path).expect("published ledger bytes");
    let mut expected_ledger_after: Option<Vec<u8>> = Some(baseline_ledger.clone());
    let mut expected_target_after: Option<Vec<u8>> = Some(target_bytes_v1.clone());
    let mut restore_marker_mode: Option<PathBuf> = None;
    let mut restore_ledger_mode: Option<PathBuf> = None;
    let mut symlink_victim: Option<(PathBuf, Vec<u8>)> = None;
    let mut ledger_symlink_victim: Option<(PathBuf, Vec<u8>)> = None;
    let tampered_expected_error = if let Some(kind) = marker_tamper {
        match kind {
            "dangling_symlink" => {
                fs::remove_file(&marker_path).unwrap();
                std::os::unix::fs::symlink(temp.path().join("missing-marker-target"), &marker_path)
                    .unwrap();
                Some("corrupt_ledger")
            }
            "valid_symlink" => {
                let victim = temp.path().join("valid-marker-victim.json");
                let bytes = fs::read(&marker_path).unwrap();
                fs::write(&victim, &bytes).unwrap();
                fs::remove_file(&marker_path).unwrap();
                std::os::unix::fs::symlink(&victim, &marker_path).unwrap();
                symlink_victim = Some((victim, bytes));
                Some("corrupt_ledger")
            }
            "directory" => {
                fs::remove_file(&marker_path).unwrap();
                fs::create_dir(&marker_path).unwrap();
                Some("corrupt_ledger")
            }
            "fifo" => {
                fs::remove_file(&marker_path).unwrap();
                let status = Command::new("mkfifo").arg(&marker_path).status().unwrap();
                assert!(status.success());
                Some("corrupt_ledger")
            }
            "chmod000" => {
                fs::set_permissions(&marker_path, fs::Permissions::from_mode(0o000)).unwrap();
                restore_marker_mode = Some(marker_path.clone());
                Some("storage")
            }
            "sha_zero" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["sha256"] = json!("0".repeat(64));
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "bytes_wrong" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                let bytes = record["bytes"].as_u64().unwrap();
                record["bytes"] = json!(bytes + 1);
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "revision_wrong" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["revision_id"] = json!(Uuid::new_v4().to_string());
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "path_conflict" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["relative_path"] = json!("deliv/other.srt");
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "ledger_missing_entry" => {
                let mut ledger: Value = serde_json::from_slice(&baseline_ledger).unwrap();
                ledger["entries"] = json!([]);
                fs::write(&ledger_path, serde_json::to_vec(&ledger).unwrap()).unwrap();
                expected_ledger_after = Some(fs::read(&ledger_path).unwrap());
                Some("corrupt_ledger")
            }
            "ledger_duplicate" => {
                let mut ledger: Value = serde_json::from_slice(&baseline_ledger).unwrap();
                let duplicate = ledger["entries"][0].clone();
                ledger["entries"].as_array_mut().unwrap().push(duplicate);
                fs::write(&ledger_path, serde_json::to_vec(&ledger).unwrap()).unwrap();
                expected_ledger_after = Some(fs::read(&ledger_path).unwrap());
                Some("corrupt_ledger")
            }
            "ledger_wrong_sha" => {
                let mut ledger: Value = serde_json::from_slice(&baseline_ledger).unwrap();
                ledger["entries"][0]["sha256"] = json!("0".repeat(64));
                fs::write(&ledger_path, serde_json::to_vec(&ledger).unwrap()).unwrap();
                expected_ledger_after = Some(fs::read(&ledger_path).unwrap());
                Some("corrupt_ledger")
            }
            "ledger_wrong_revision" => {
                let mut ledger: Value = serde_json::from_slice(&baseline_ledger).unwrap();
                ledger["entries"][0]["source"]["revision_number"] = json!(99);
                fs::write(&ledger_path, serde_json::to_vec(&ledger).unwrap()).unwrap();
                expected_ledger_after = Some(fs::read(&ledger_path).unwrap());
                Some("corrupt_ledger")
            }
            "target_missing" => {
                fs::remove_file(&target).unwrap();
                expected_target_after = None;
                Some("corrupt_ledger")
            }
            "target_replaced" => {
                fs::write(&target, b"tampered-target-bytes").unwrap();
                expected_target_after = Some(fs::read(&target).unwrap());
                Some("corrupt_ledger")
            }
            "published_extra_field" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["unexpected_extra"] = json!("tamper");
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "published_missing_overwrite" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record.as_object_mut().unwrap().remove("overwrite");
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "published_wrong_overwrite" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                let flipped = !record["overwrite"].as_bool().unwrap();
                record["overwrite"] = json!(flipped);
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "published_future_version" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["version"] = json!(2);
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "published_duplicate_key" => {
                let record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                let text = serde_json::to_string(&record).unwrap();
                let duplicated = text.replace(
                    "\"overwrite\":false",
                    "\"overwrite\":false,\"overwrite\":false",
                )
                .replace(
                    "\"overwrite\":true",
                    "\"overwrite\":true,\"overwrite\":true",
                );
                assert_ne!(duplicated, text, "duplicate json key injection");
                fs::write(&marker_path, duplicated).unwrap();
                Some("corrupt_ledger")
            }
            "preparing_traversal" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["state"] = json!("preparing");
                record["relative_path"] = json!("../escape.srt");
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "preparing_absolute" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["state"] = json!("preparing");
                record["relative_path"] = json!("/tmp/escape.srt");
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "preparing_empty_path" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["state"] = json!("preparing");
                record["relative_path"] = json!("");
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "preparing_missing_revision" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["state"] = json!("preparing");
                record.as_object_mut().unwrap().remove("revision_id");
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "preparing_missing_overwrite" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["state"] = json!("preparing");
                record.as_object_mut().unwrap().remove("overwrite");
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "preparing_missing_bytes" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["state"] = json!("preparing");
                record.as_object_mut().unwrap().remove("bytes");
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "preparing_extra_field" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["state"] = json!("preparing");
                record["unexpected_extra"] = json!("tamper");
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "preparing_future_version" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["state"] = json!("preparing");
                record["version"] = json!(2);
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "preparing_future_state" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["state"] = json!("future_state");
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "preparing_bad_uuid" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["state"] = json!("preparing");
                record["revision_id"] = json!("not-a-uuid");
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "preparing_noncanonical_uuid" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["state"] = json!("preparing");
                record["revision_id"] = json!(Uuid::new_v4().simple().to_string());
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "preparing_bad_format" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["state"] = json!("preparing");
                record["format"] = json!("mp4");
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "preparing_bad_bytes" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["state"] = json!("preparing");
                record["bytes"] = json!("5");
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "preparing_bad_sha" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["state"] = json!("preparing");
                record["sha256"] = json!("A".repeat(64));
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "preparing_missing_revision_version" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["state"] = json!("preparing");
                record["revision_id"] = json!(Uuid::new_v4().to_string());
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "preparing_revision_mismatch" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["state"] = json!("preparing");
                record["revision_number"] = json!(2);
                fs::write(&marker_path, serde_json::to_vec(&record).unwrap()).unwrap();
                Some("corrupt_ledger")
            }
            "preparing_duplicate_key" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
                record["state"] = json!("preparing");
                let text = serde_json::to_string(&record).unwrap();
                let duplicated = text
                    .replace(
                        "\"overwrite\":false",
                        "\"overwrite\":false,\"overwrite\":false",
                    )
                    .replace(
                        "\"overwrite\":true",
                        "\"overwrite\":true,\"overwrite\":true",
                    );
                assert_ne!(duplicated, text);
                fs::write(&marker_path, duplicated).unwrap();
                Some("corrupt_ledger")
            }
            "ledger_extra_top" => {
                let mut ledger: Value = serde_json::from_slice(&baseline_ledger).unwrap();
                ledger["unexpected_extra"] = json!("tamper");
                fs::write(&ledger_path, serde_json::to_vec(&ledger).unwrap()).unwrap();
                expected_ledger_after = Some(fs::read(&ledger_path).unwrap());
                Some("corrupt_ledger")
            }
            "ledger_duplicate_key" => {
                let text = String::from_utf8(baseline_ledger.clone()).unwrap();
                let duplicated = text.replace(
                    "\"version\":2",
                    "\"version\":2,\"version\":2",
                );
                assert_ne!(duplicated, text);
                fs::write(&ledger_path, duplicated).unwrap();
                expected_ledger_after = Some(fs::read(&ledger_path).unwrap());
                Some("corrupt_ledger")
            }
            "ledger_symlink" => {
                let victim = temp.path().join("ledger-symlink-victim.json");
                fs::rename(&ledger_path, &victim).unwrap();
                std::os::unix::fs::symlink(&victim, &ledger_path).unwrap();
                expected_ledger_after = None;
                ledger_symlink_victim = Some((victim, baseline_ledger.clone()));
                Some("corrupt_ledger")
            }
            "ledger_dangling_symlink" => {
                fs::remove_file(&ledger_path).unwrap();
                std::os::unix::fs::symlink(temp.path().join("missing-ledger.json"), &ledger_path)
                    .unwrap();
                expected_ledger_after = None;
                Some("corrupt_ledger")
            }
            "ledger_directory" => {
                fs::remove_file(&ledger_path).unwrap();
                fs::create_dir(&ledger_path).unwrap();
                expected_ledger_after = None;
                Some("corrupt_ledger")
            }
            "ledger_fifo" => {
                fs::remove_file(&ledger_path).unwrap();
                let status = Command::new("mkfifo").arg(&ledger_path).status().unwrap();
                assert!(status.success());
                expected_ledger_after = None;
                Some("corrupt_ledger")
            }
            "ledger_oversize" => {
                let bytes = vec![b' '; 4 * 1024 * 1024 + 1];
                fs::write(&ledger_path, &bytes).unwrap();
                expected_ledger_after = Some(bytes);
                Some("corrupt_ledger")
            }
            "ledger_chmod000" => {
                fs::set_permissions(&ledger_path, fs::Permissions::from_mode(0o000)).unwrap();
                restore_ledger_mode = Some(ledger_path.clone());
                Some("storage")
            }
            "ledger_invalid_json" => {
                fs::write(&ledger_path, b"{").unwrap();
                expected_ledger_after = Some(b"{".to_vec());
                Some("corrupt_ledger")
            }
            "ledger_non_utf8" => {
                fs::write(&ledger_path, b"\xff\xfe").unwrap();
                expected_ledger_after = Some(b"\xff\xfe".to_vec());
                Some("corrupt_ledger")
            }
            other => panic!("unknown marker tamper kind: {other}"),
        }
    } else {
        None
    };

    let v2 = mcp2
        .project_task(
            &fixture.folder,
            "apply_edit",
            Some(apply_edit_input(
                &fixture.project_id,
                "r4-cursor-v2",
                json!(fixture.v1_id),
                json!([{"op": "remove_range", "start_frame": 10, "end_frame": 15}]),
                "none",
                true,
            )),
            false,
        )
        .expect_ok("advance current cursor to v2 while sync export response held")
        .0;
    let v2_id = v2["commit"]["revision_id"].as_str().unwrap().to_string();
    assert_ne!(v2_id, fixture.v1_id);
    let manifest_current_v2 = read_manifest(&data, &fixture.project_id);
    assert_eq!(manifest_current_v2["current"], json!(v2_id));
    assert_eq!(manifest_current_v2["revisions"].as_array().unwrap().len(), 2);

    if kill_owner {
        let stderr = service.take().expect("service").force_kill();
        assert!(!stderr.contains("panic"), "service stderr: {stderr}");
    }
    {
        let mut guard = state.0.lock().unwrap();
        guard.release = true;
        state.1.notify_all();
    }
    let recovery_started = Instant::now();
    let response = mcp1.recv_for_id(req_id, Duration::from_secs(5));
    let reply = McpClient::tool_call_value(response);
    assert!(
        recovery_started.elapsed() < Duration::from_secs(5),
        "selector={selector:?} kill_owner={kill_owner} overwrite={overwrite} tamper={marker_tamper:?}: recovery too slow: {:?}",
        recovery_started.elapsed()
    );
    if let Some(expected_code) = tampered_expected_error {
        match reply {
            Reply::Tool { is_error: true, payload, .. } => {
                assert_eq!(payload["ok"], json!(false), "{payload}");
                assert_eq!(payload["error"]["code"], json!(expected_code), "{payload}");
            }
            other => panic!("tampered marker must fail closed with {expected_code}: {other:?}"),
        }
    } else {
        let recovered = reply
            .expect_ok("recover sync export with marker revision after cursor advance")
            .0;
        assert_eq!(recovered["ok"], json!(true), "{recovered}");
        assert_eq!(recovered["action"], json!("export"), "{recovered}");
        assert_eq!(recovered["result"]["version"]["id"], json!(fixture.v1_id), "{recovered}");
        assert_eq!(recovered["result"]["version"]["number"], json!(1), "{recovered}");
        assert_eq!(recovered["result"]["relative_path"], json!(relative), "{recovered}");
        assert_eq!(recovered["result"]["bytes"], json!(target_bytes_v1.len()), "{recovered}");
    }
    if let Some(expected_target) = &expected_target_after {
        assert_eq!(fs::read(&target).unwrap(), *expected_target);
    } else {
        assert!(!target.exists(), "missing target must not be recreated");
    }
    if let Some(path) = restore_ledger_mode {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    if let Some(expected_ledger) = &expected_ledger_after {
        assert_eq!(fs::read(&ledger_path).unwrap(), *expected_ledger);
    } else {
        let ledger_meta = fs::symlink_metadata(&ledger_path).unwrap();
        assert!(
            !ledger_meta.file_type().is_file(),
            "ledger tamper should leave non-regular path untouched"
        );
    }
    if let Some((victim, expected)) = &ledger_symlink_victim {
        assert_eq!(fs::read(victim).unwrap(), *expected);
        assert!(fs::symlink_metadata(&ledger_path).unwrap().file_type().is_symlink());
    }
    let manifest_after = read_manifest(&data, &fixture.project_id);
    assert_eq!(manifest_after["current"], json!(v2_id));
    assert_eq!(manifest_after["revisions"].as_array().unwrap().len(), 2);
    if let Some(path) = restore_marker_mode {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    if let Some((victim, expected)) = symlink_victim {
        assert_eq!(fs::read(&victim).unwrap(), expected);
        assert!(fs::symlink_metadata(&marker_path).unwrap().file_type().is_symlink());
    }

    {
        let mut guard = state.0.lock().unwrap();
        guard.stop = true;
        guard.release = true;
        state.1.notify_all();
    }
    let _ = fs::remove_file(&endpoint);
    proxy_thread.join().expect("join sync proxy");
    if kill_owner {
        let _ = fs::remove_file(&real_socket);
        let restarted = RealService::start(&data, &[]);
        let mut ping = OwnerClient::connect(&data).expect("connect restarted owner");
        ping.set_timeout(Duration::from_secs(2)).expect("ping timeout");
        assert_eq!(
            ping.ping().expect("restarted owner ping").service_pid,
            restarted.pid()
        );
        drop(ping);
        let stderr = restarted.stop_graceful();
        assert!(!stderr.contains("panic"), "restarted service stderr: {stderr}");
    } else {
        fs::rename(&real_socket, &endpoint).expect("restore owner socket");
        let stderr = service.take().expect("service").stop_graceful();
        assert!(!stderr.contains("panic"), "service stderr: {stderr}");
    }
    let (status, stderr) = mcp1.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    let (status, stderr) = mcp2.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn owner_sync_export_current_recovers_marker_revision_after_cursor_advance() {
    let _guard = serial();
    // default/current/latest/alias selectors, owner alive and killed, with
    // overwrite=false and pre-existing-output overwrite=true variants.
    run_owner_sync_export_selector_recovery_case(None, false, false, false, None);
    run_owner_sync_export_selector_recovery_case(Some("current"), true, false, false, None);
    run_owner_sync_export_selector_recovery_case(Some("latest"), false, true, true, None);
    run_owner_sync_export_selector_recovery_case(Some("v1"), false, false, false, None);
}

#[test]
fn owner_export_nonregular_marker_fails_closed_for_alive_and_dead_owner() {
    let _guard = serial();
    run_owner_sync_export_selector_recovery_case(None, false, false, false, Some("dangling_symlink"));
    run_owner_sync_export_selector_recovery_case(
        Some("current"),
        true,
        false,
        false,
        Some("valid_symlink"),
    );
    run_owner_sync_export_selector_recovery_case(None, false, true, true, Some("directory"));
    run_owner_sync_export_selector_recovery_case(None, false, false, false, Some("fifo"));
    run_owner_sync_export_selector_recovery_case(None, false, false, false, Some("chmod000"));
}

#[test]
fn owner_export_published_marker_mismatches_fail_closed_fast() {
    let _guard = serial();
    run_owner_sync_export_selector_recovery_case(None, false, false, false, Some("sha_zero"));
    run_owner_sync_export_selector_recovery_case(
        Some("current"),
        true,
        false,
        false,
        Some("bytes_wrong"),
    );
    run_owner_sync_export_selector_recovery_case(None, false, false, false, Some("revision_wrong"));
    run_owner_sync_export_selector_recovery_case(None, false, false, false, Some("path_conflict"));
    run_owner_sync_export_selector_recovery_case(
        None,
        false,
        false,
        false,
        Some("ledger_missing_entry"),
    );
    run_owner_sync_export_selector_recovery_case(
        Some("current"),
        true,
        false,
        false,
        Some("ledger_duplicate"),
    );
    run_owner_sync_export_selector_recovery_case(
        Some("latest"),
        false,
        true,
        true,
        Some("ledger_wrong_sha"),
    );
    run_owner_sync_export_selector_recovery_case(
        None,
        false,
        false,
        false,
        Some("ledger_wrong_revision"),
    );
    run_owner_sync_export_selector_recovery_case(None, false, false, false, Some("target_missing"));
    run_owner_sync_export_selector_recovery_case(
        Some("v1"),
        true,
        false,
        false,
        Some("target_replaced"),
    );
}

#[test]
fn owner_export_marker_strict_schema_and_preparing_fail_closed_fast() {
    let _guard = serial();
    run_owner_sync_export_selector_recovery_case(
        None,
        false,
        false,
        false,
        Some("published_extra_field"),
    );
    run_owner_sync_export_selector_recovery_case(
        Some("current"),
        true,
        false,
        false,
        Some("published_missing_overwrite"),
    );
    run_owner_sync_export_selector_recovery_case(
        None,
        false,
        false,
        false,
        Some("published_wrong_overwrite"),
    );
    run_owner_sync_export_selector_recovery_case(
        Some("latest"),
        false,
        true,
        true,
        Some("published_wrong_overwrite"),
    );
    run_owner_sync_export_selector_recovery_case(
        Some("v1"),
        false,
        false,
        false,
        Some("published_future_version"),
    );
    run_owner_sync_export_selector_recovery_case(
        None,
        true,
        false,
        false,
        Some("published_duplicate_key"),
    );
    for (overwrite, preexisting, case) in [
        (false, false, "preparing_traversal"),
        (false, false, "preparing_absolute"),
        (false, false, "preparing_empty_path"),
        (false, false, "preparing_missing_revision"),
        (false, false, "preparing_missing_overwrite"),
        (false, false, "preparing_missing_bytes"),
        (false, false, "preparing_extra_field"),
        (false, false, "preparing_future_version"),
        (false, false, "preparing_future_state"),
        (false, false, "preparing_bad_uuid"),
        (false, false, "preparing_noncanonical_uuid"),
        (false, false, "preparing_bad_format"),
        (false, false, "preparing_bad_bytes"),
        (false, false, "preparing_bad_sha"),
        (false, false, "preparing_missing_revision_version"),
        (false, false, "preparing_revision_mismatch"),
        (false, false, "preparing_duplicate_key"),
        (true, true, "preparing_traversal"),
    ] {
        run_owner_sync_export_selector_recovery_case(
            None,
            false,
            overwrite,
            preexisting,
            Some(case),
        );
    }
    run_owner_sync_export_selector_recovery_case(
        Some("current"),
        true,
        false,
        false,
        Some("preparing_extra_field"),
    );
    run_owner_sync_export_selector_recovery_case(
        Some("current"),
        false,
        false,
        false,
        Some("preparing_traversal"),
    );
}

#[test]
fn owner_export_ledger_strict_schema_and_file_safety_fail_closed_fast() {
    let _guard = serial();
    for (selector, kill_owner, overwrite, preexisting, case) in [
        (None, false, false, false, "ledger_extra_top"),
        (Some("current"), true, false, false, "ledger_duplicate_key"),
        (None, false, false, false, "ledger_symlink"),
        (Some("latest"), true, true, true, "ledger_symlink"),
        (None, false, false, false, "ledger_dangling_symlink"),
        (None, false, false, false, "ledger_directory"),
        (None, false, false, false, "ledger_fifo"),
        (Some("v1"), true, false, false, "ledger_oversize"),
        (None, false, false, false, "ledger_chmod000"),
        (None, false, false, false, "ledger_invalid_json"),
        (None, false, false, false, "ledger_non_utf8"),
    ] {
        run_owner_sync_export_selector_recovery_case(
            selector,
            kill_owner,
            overwrite,
            preexisting,
            Some(case),
        );
    }
}

#[test]
fn owner_unconfirmed_job_envelope_preserves_structured_retry_fields() {
    let _guard = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media");
    fs::create_dir_all(&workspace).unwrap();
    let source = temp.path().join("source.mp4");
    make_source_video(&source);
    let data = temp.path().join("data");
    let service = RealService::start(&data, &[]);
    let mut mcp = McpClient::spawn(&data);
    mcp.initialize();
    let fixture = create_v1_with_caption(&mut mcp, &workspace, &data, &source);
    let manifest_before = manifest_bytes(&data, &fixture.project_id);
    fs::copy(&source, workspace.join("unconfirmed.mp4")).unwrap();
    let canonical_data = fs::canonicalize(&data).expect("canonical data");
    let endpoint = service.endpoint.clone();
    let real_socket = endpoint.with_extension("sock.real");
    fs::rename(&endpoint, &real_socket).expect("move owner socket aside");
    let listener = UnixListener::bind(&endpoint).expect("bind fake owner");
    fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();

    #[derive(Default)]
    struct FakeState {
        tool_seen: bool,
        cancel_seen: bool,
        stop: bool,
    }
    let state = Arc::new((StdMutex::new(FakeState::default()), std::sync::Condvar::new()));
    let fake_data_dir = canonical_data.clone();
    let fake_state = state.clone();
    let fake_thread = thread::spawn(move || {
        let handler_state = fake_state.clone();
        let handler = Arc::new(move |stream: UnixStream, conn_state: Arc<(StdMutex<FakeState>, std::sync::Condvar)>| {
            let mut stream = stream;
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                let Ok(request) = serde_json::from_str::<Value>(line.trim_end()) else {
                    return;
                };
                let id = request["id"].clone();
                let response = match request["method"].as_str().unwrap_or("") {
                    "owner.ping" => json!({
                        "id": id,
                        "ok": true,
                        "result": {
                            "protocol_version": OWNER_PROTOCOL_VERSION,
                            "service_pid": std::process::id(),
                            "instance_id": "fake-unconfirmed-struct",
                            "data_dir": fake_data_dir,
                            "read_only": true,
                        }
                    }),
                    "request.begin" => json!({"id": id, "ok": true, "result": {"armed": true}}),
                    "request.cancel" => {
                        let mut guard = conn_state.0.lock().unwrap();
                        guard.cancel_seen = true;
                        conn_state.1.notify_all();
                        json!({"id": id, "ok": true, "result": {"cancelled": true}})
                    }
                    "tool.call" => {
                        let mut guard = conn_state.0.lock().unwrap();
                        guard.tool_seen = true;
                        conn_state.1.notify_all();
                        while !guard.cancel_seen && !guard.stop {
                            guard = conn_state.1.wait(guard).unwrap();
                        }
                        if guard.stop {
                            return;
                        }
                        drop(guard);
                        drop(stream);
                        return;
                    }
                    _ => json!({
                        "id": id,
                        "ok": false,
                        "error": {"code": "unknown_method", "message": "unknown"}
                    }),
                };
                let text = format!("{}\n", response);
                if stream.write_all(text.as_bytes()).is_err() || stream.flush().is_err() {
                    return;
                }
            }
        });
        let mut conns = Vec::new();
        while !handler_state.0.lock().unwrap().stop {
            match accept_blocking_stream(&listener) {
                Ok(stream) => {
                    let state = handler_state.clone();
                    let handler = handler.clone();
                    conns.push(thread::spawn(move || handler(stream, state)));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        for conn in conns {
            let _ = conn.join();
        }
    });

    let submitted = mcp
        .project_task(
            &fixture.folder,
            "import",
            Some(json!({"kind": "video", "path": "unconfirmed.mp4"})),
            true,
        )
        .expect_ok("submit unconfirmed import job")
        .0;
    let job_id = submitted["job_id"].as_str().unwrap().to_string();
    wait_until(
        Duration::from_secs(10),
        "fake owner received import tool.call",
        || state.0.lock().unwrap().tool_seen,
    );
    let cancel_payload = mcp
        .tool_call("job_cancel", json!({"job_id": job_id}))
        .expect_ok("job_cancel unconfirmed import")
        .0;
    assert_eq!(cancel_payload["state"], json!("running"), "{cancel_payload}");
    assert_eq!(
        cancel_payload["cancel_confirmation"],
        json!("pending_verification")
    );
    let stderr = service.force_kill();
    assert!(!stderr.contains("panic"), "service stderr: {stderr}");
    let final_status = poll_job_terminal(&mut mcp, &job_id, Duration::from_secs(20));
    assert_eq!(final_status["state"], json!("completed"), "{final_status}");
    assert_eq!(final_status["result"]["ok"], json!(false), "{final_status}");
    let error = &final_status["result"]["error"];
    assert_eq!(error["code"], json!("owner_unconfirmed"), "{final_status}");
    assert_eq!(error["retryable"], json!(true), "{final_status}");
    assert_eq!(
        error["details"]["state"],
        json!("pending_verification"),
        "{final_status}"
    );
    assert!(error["details"]["next_step"].is_string(), "{final_status}");
    assert_eq!(manifest_bytes(&data, &fixture.project_id), manifest_before);

    {
        let mut guard = state.0.lock().unwrap();
        guard.stop = true;
        state.1.notify_all();
    }
    let _ = fs::remove_file(&endpoint);
    let _ = fs::rename(&real_socket, &endpoint);
    fake_thread.join().expect("join fake owner");
    let (status, stderr) = mcp.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
}
