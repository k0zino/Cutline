//! A01: R01/R02 retry and duplicate-edit checks over real stdio MCP.
//!
//! Every branch starts from a fresh temporary data directory and an empty media
//! directory, opens/binds it, then copies a 2s/25fps synthetic clip (with audio)
//! into the workspace and imports it as `a1`. A v1 of exactly 50 frames is
//! created before any retry scenario.
//!
//! The tests encode the target behavior in docs/alpha/CONTRACTS.md K1/K2 and
//! docs/alpha/VERIFY.md R01/R02. On the current baseline the `current` branch
//! reproduces 50 -> 45 -> 40 and the fixed-request-id branches fail at the
//! protocol layer (unknown input fields); these are expected red assertions for
//! B01/B03 to make green. Explicit-null v1 creation and the legacy explicit-v1
//! parent-conflict check document behavior that must be preserved.
//!
//! Process handling: every spawned child (ffmpeg/ffprobe and `cutline mcp
//! serve`) has a total deadline, is killed and reaped on timeout/panic, and its
//! stdout is checked line-by-line as pure JSON-RPC while stderr must stay empty
//! by default.

use std::{
    collections::BTreeSet,
    fs,
    io::{BufRead as _, BufReader, Read as _, Write as _},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use uuid::Uuid;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const PROCESS_TOTAL_TIMEOUT: Duration = Duration::from_secs(180);
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(60);

fn cutline_binary() -> PathBuf {
    match std::env::var_os("CUTLINE_BIN") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from(env!("CARGO_BIN_EXE_cutline")),
    }
}

fn clip_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let head: String = text.chars().take(max_chars).collect();
    format!("{head}…")
}

// ---------------------------------------------------------------------------
// Child process helpers with total deadline + kill/reap
// ---------------------------------------------------------------------------

struct CommandOutput {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

fn run_with_timeout(mut command: Command, timeout: Duration, label: &str) -> CommandOutput {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap_or_else(|error| panic!("{label}: spawn failed: {error}"));
    let stdout = child.stdout.take().expect("child stdout pipe");
    let stderr = child.stderr.take().expect("child stderr pipe");
    let stdout_thread = thread::spawn(move || {
        let mut reader = stdout;
        let mut text = String::new();
        let _ = reader.read_to_string(&mut text);
        text
    });
    let stderr_thread = thread::spawn(move || {
        let mut reader = stderr;
        let mut text = String::new();
        let _ = reader.read_to_string(&mut text);
        text
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_thread.join();
                    let _ = stderr_thread.join();
                    panic!("{label}: process exceeded total timeout {timeout:?}");
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{label}: wait failed: {error}");
            }
        }
    };
    let stdout = stdout_thread.join().expect("stdout reader thread");
    let stderr = stderr_thread.join().expect("stderr reader thread");
    CommandOutput { status, stdout, stderr }
}

// ---------------------------------------------------------------------------
// JSON-RPC stdio client for `cutline mcp serve --data <dir>`
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum ToolReply {
    RpcError { code: i64, message: String },
    Result { is_error: bool, payload: Value },
}

impl ToolReply {
    fn describe(&self) -> String {
        match self {
            Self::RpcError { code, message } => format!("JSON-RPC error {code}: {message}"),
            Self::Result { is_error, payload } => {
                format!("tools/call isError={is_error}, payload={}", clip_text(&payload.to_string(), 900))
            }
        }
    }

    fn expect_ok(self, what: &str) -> Result<Value, String> {
        match self {
            Self::Result { is_error: false, payload } if payload["ok"] == json!(true) => Ok(payload),
            Self::Result { is_error: false, payload } => Err(format!(
                "{what}: tool success is missing ok=true: {}",
                clip_text(&payload.to_string(), 900)
            )),
            Self::Result { is_error: true, payload } => Err(format!(
                "{what}: tool isError=true: {}",
                clip_text(&payload.to_string(), 900)
            )),
            Self::RpcError { code, message } => Err(format!("{what}: JSON-RPC error {code}: {message}")),
        }
    }

    fn is_clear_rejection(&self) -> bool {
        match self {
            Self::RpcError { message, .. } => !message.is_empty(),
            Self::Result { is_error: true, payload } => {
                payload["ok"] == json!(false)
                    && payload["error"]["code"].as_str().is_some_and(|code| !code.is_empty())
                    && payload["error"]["message"].as_str().is_some_and(|message| !message.is_empty())
            }
            Self::Result { .. } => false,
        }
    }

    /// Require a structured business error (`isError=true`, `ok=false`) with
    /// an allowed machine-readable code and a non-empty message.
    fn expect_structured_error(self, allowed_codes: &[&str], what: &str) -> Result<String, String> {
        match self {
            Self::Result { is_error: true, payload } => {
                let code = payload["error"]["code"].as_str().unwrap_or("");
                let message = payload["error"]["message"].as_str().unwrap_or("");
                if payload["ok"] != json!(false) {
                    return Err(format!(
                        "{what}: expected ok=false in error envelope: {}",
                        clip_text(&payload.to_string(), 700)
                    ));
                }
                if !allowed_codes.contains(&code) {
                    return Err(format!(
                        "{what}: expected structured error code in {allowed_codes:?}, got code={code:?} message={message:?}"
                    ));
                }
                if message.is_empty() {
                    return Err(format!("{what}: structured error code={code:?} has empty message"));
                }
                Ok(code.to_string())
            }
            other => Err(format!(
                "{what}: expected structured business error {allowed_codes:?}, got {}",
                other.describe()
            )),
        }
    }
}

struct RpcClient {
    label: String,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    stdout_thread: Option<thread::JoinHandle<Vec<String>>>,
    stderr_thread: Option<thread::JoinHandle<String>>,
    deadline: Instant,
    next_id: u64,
    expected_responses: usize,
}

struct Finished {
    label: String,
    status: Option<ExitStatus>,
    timed_out: bool,
    lines: Vec<String>,
    stderr: String,
    expected_responses: usize,
}

impl Finished {
    fn assert_clean_ok(&self) {
        assert!(
            !self.timed_out,
            "{}: child exceeded total timeout {:?}",
            self.label, PROCESS_TOTAL_TIMEOUT
        );
        let status = self
            .status
            .unwrap_or_else(|| panic!("{}: child exit status unavailable", self.label));
        assert!(
            status.success(),
            "{}: server exited with {:?}; stderr={:?}",
            self.label, status, self.stderr
        );
        assert!(
            self.stderr.is_empty(),
            "{}: default stderr must stay quiet, got {:?}",
            self.label, self.stderr
        );
        assert_eq!(
            self.lines.len(),
            self.expected_responses,
            "{}: stdout line count {} != expected response count {} (extra logs or missing responses): {:?}",
            self.label,
            self.lines.len(),
            self.expected_responses,
            self.lines
        );
        for line in &self.lines {
            let value: Value = serde_json::from_str(line).unwrap_or_else(|error| {
                panic!("{}: stdout line is not JSON ({error}): {line:?}", self.label)
            });
            match &value {
                Value::Object(_) => assert_protocol_response(&value, line, &self.label),
                Value::Array(items) => {
                    assert!(!items.is_empty(), "{}: empty batch response line: {line:?}", self.label);
                    for item in items {
                        assert_protocol_response(item, line, &self.label);
                    }
                }
                _ => panic!("{}: stdout line is not a JSON-RPC response or batch: {line:?}", self.label),
            }
        }
    }
}

fn assert_protocol_response(value: &Value, line: &str, label: &str) {
    assert_eq!(value["jsonrpc"], "2.0", "{label}: non-protocol stdout line: {line:?}");
    assert!(
        value.get("result").is_some() || value.get("error").is_some(),
        "{label}: stdout line is not a JSON-RPC response: {line:?}"
    );
}

impl RpcClient {
    fn spawn(data: &Path, label: &str) -> Self {
        let mut command = Command::new(cutline_binary());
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
        command
            .arg("mcp")
            .arg("serve")
            .arg("--data")
            .arg(data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .unwrap_or_else(|error| panic!("{label}: spawn cutline mcp serve failed: {error}"));
        let stdin = child.stdin.take().expect("child stdin");
        let stdout = child.stdout.take().expect("child stdout");
        let stderr = child.stderr.take().expect("child stderr");
        let (tx, lines) = mpsc::channel();
        let stdout_thread = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut raw_lines = Vec::new();
            let mut buffer = String::new();
            loop {
                buffer.clear();
                match reader.read_line(&mut buffer) {
                    Ok(0) => break,
                    Ok(_) => {
                        let line = buffer.trim_end_matches(['\n', '\r']).to_string();
                        raw_lines.push(line.clone());
                        let _ = tx.send(line);
                    }
                    Err(_) => break,
                }
            }
            raw_lines
        });
        let stderr_thread = thread::spawn(move || {
            let mut reader = stderr;
            let mut text = String::new();
            let _ = reader.read_to_string(&mut text);
            text
        });
        Self {
            label: label.to_string(),
            child: Some(child),
            stdin: Some(stdin),
            lines,
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
            deadline: Instant::now() + PROCESS_TOTAL_TIMEOUT,
            next_id: 1,
            expected_responses: 0,
        }
    }

    fn allocate_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn abort_timeout(&mut self, reason: &str) -> ! {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        panic!("{}: {reason}", self.label);
    }

    fn ensure_deadline(&mut self, context: &str) {
        if Instant::now() >= self.deadline {
            self.abort_timeout(&format!(
                "total timeout {:?} exceeded during {context}",
                PROCESS_TOTAL_TIMEOUT
            ));
        }
    }

    fn write_message(&mut self, message: &Value) {
        let text = serde_json::to_string(message).expect("serialize JSON-RPC message");
        let outcome = {
            let stdin = self.stdin.as_mut().unwrap_or_else(|| panic!("{}: stdin closed", self.label));
            writeln!(stdin, "{text}").and_then(|_| stdin.flush())
        };
        if let Err(error) = outcome {
            self.abort_timeout(&format!("failed to write to child stdin: {error}"));
        }
    }

    fn recv_response(&mut self, id: u64) -> Value {
        self.ensure_deadline("waiting for response");
        let remaining = self
            .deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_else(|| Duration::from_secs(0));
        let timeout = remaining.min(REQUEST_TIMEOUT);
        let received = self.lines.recv_timeout(timeout);
        let line = match received {
            Ok(line) => line,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.abort_timeout(&format!(
                    "timed out after {:?} waiting for response id {id} (request/total deadline)",
                    timeout
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.abort_timeout(&format!("server closed stdout before responding to id {id}"));
            }
        };
        let value: Value = serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("{}: stdout line is not JSON ({error}): {line:?}", self.label));
        assert_eq!(value["jsonrpc"], json!("2.0"), "{}: bad envelope: {value}", self.label);
        assert_eq!(value["id"], json!(id), "{}: response id mismatch: {value}", self.label);
        assert!(
            value.get("result").is_some() || value.get("error").is_some(),
            "{}: response has neither result nor error: {value}",
            self.label
        );
        value
    }

    fn rpc_call(&mut self, method: &str, params: Value) -> Value {
        let id = self.allocate_id();
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.write_message(&message);
        self.expected_responses += 1;
        self.recv_response(id)
    }

    fn notify(&mut self, method: &str, params: Value) {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.write_message(&message);
    }

    fn initialize(&mut self) {
        let response = self.rpc_call(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "a01-mcp-edit-retry", "version": "0"}
            }),
        );
        assert!(
            response.get("error").is_none(),
            "{}: initialize failed: {response}",
            self.label
        );
        assert_eq!(response["result"]["serverInfo"]["name"], json!("cutline"), "{}: wrong server", self.label);
        assert_eq!(
            response["result"]["serverInfo"]["version"],
            json!(env!("CARGO_PKG_VERSION")),
            "{}: wrong server version",
            self.label
        );
        assert!(response["result"]["protocolVersion"].is_string());
        self.notify("notifications/initialized", json!({}));
    }

    fn tool_call(&mut self, name: &str, arguments: Value) -> ToolReply {
        let response = self.rpc_call("tools/call", json!({"name": name, "arguments": arguments}));
        if let Some(error) = response.get("error") {
            let code = error["code"].as_i64().unwrap_or(0);
            let message = error["message"].as_str().unwrap_or("<missing message>").to_string();
            return ToolReply::RpcError { code, message };
        }
        let result = &response["result"];
        assert!(result.is_object(), "{}: tools/call result must be object: {response}", self.label);
        let is_error = result["isError"].as_bool().expect("tools/call result.isError bool");
        let content = result["content"].as_array().expect("tools/call result.content array");
        assert!(!content.is_empty(), "{}: tools/call content empty: {response}", self.label);
        let text = content[0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{}: content[0] missing text: {response}", self.label));
        let payload: Value = serde_json::from_str(text).unwrap_or_else(|error| {
            panic!(
                "{}: tool text block is not JSON ({error}): {}",
                self.label,
                clip_text(text, 500)
            )
        });
        ToolReply::Result { is_error, payload }
    }

    fn project_task(&mut self, folder: &str, action: &str, input: Option<Value>, job: bool) -> ToolReply {
        let mut arguments = json!({"folder": folder, "action": action});
        if let Some(input) = input {
            arguments["input"] = input;
        }
        if job {
            arguments["job"] = json!(true);
        }
        self.tool_call("project_task", arguments)
    }

    fn finish(mut self) -> Finished {
        let label = self.label.clone();
        let expected_responses = self.expected_responses;
        drop(self.stdin.take());
        let mut timed_out = false;
        let status = if let Some(mut child) = self.child.take() {
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => break Some(status),
                    Ok(None) => {
                        if Instant::now() >= self.deadline {
                            timed_out = true;
                            let _ = child.kill();
                            break child.wait().ok();
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!("{label}: wait failed: {error}");
                    }
                }
            }
        } else {
            None
        };
        let lines = self
            .stdout_thread
            .take()
            .expect("stdout thread")
            .join()
            .expect("stdout thread join");
        let stderr = self
            .stderr_thread
            .take()
            .expect("stderr thread")
            .join()
            .expect("stderr thread join");
        Finished { label, status, timed_out, lines, stderr, expected_responses }
    }
}

impl Drop for RpcClient {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if let Some(mut child) = self.child.take() {
            match child.try_wait() {
                Ok(Some(_)) => {}
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Test fixture: 2s/25fps synthetic clip with audio + fresh data/media layout
// ---------------------------------------------------------------------------

fn make_source_video(path: &Path) {
    let mut command = Command::new("ffmpeg");
    command.args([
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
    ]);
    command.arg(path);
    let output = run_with_timeout(command, FFMPEG_TIMEOUT, "ffmpeg synthetic source");
    assert!(
        output.status.success(),
        "ffmpeg failed: status={:?} stderr={}",
        output.status,
        output.stderr
    );
}

fn probe_video_frames_and_rate(path: &Path) -> (i64, String) {
    let mut command = Command::new("ffprobe");
    command.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-count_frames",
        "-show_entries",
        "stream=nb_read_frames,r_frame_rate",
        "-of",
        "default=noprint_wrappers=1",
    ]);
    command.arg(path);
    let output = run_with_timeout(command, FFMPEG_TIMEOUT, "ffprobe frames");
    assert!(output.status.success(), "ffprobe failed: stderr={}", output.stderr);
    let mut frames = None;
    let mut rate = None;
    for line in output.stdout.lines() {
        if let Some(raw) = line.trim().strip_prefix("nb_read_frames=") {
            frames = raw.parse::<i64>().ok();
        }
        if let Some(raw) = line.trim().strip_prefix("r_frame_rate=") {
            rate = Some(raw.to_string());
        }
    }
    (
        frames.unwrap_or_else(|| panic!("ffprobe missing frame count: {:?}", output.stdout)),
        rate.unwrap_or_else(|| panic!("ffprobe missing frame rate: {:?}", output.stdout)),
    )
}

fn probe_audio_codec(path: &Path) -> String {
    let mut command = Command::new("ffprobe");
    command.args([
        "-v",
        "error",
        "-select_streams",
        "a:0",
        "-show_entries",
        "stream=codec_name",
        "-of",
        "default=noprint_wrappers=1:nokey=1",
    ]);
    command.arg(path);
    let output = run_with_timeout(command, FFMPEG_TIMEOUT, "ffprobe audio");
    assert!(output.status.success(), "ffprobe audio failed: stderr={}", output.stderr);
    output.stdout.trim().to_string()
}

struct Branch {
    _temp: tempfile::TempDir,
    source: PathBuf,
    media: PathBuf,
    data: PathBuf,
    source_bytes: Vec<u8>,
}

impl Branch {
    fn new(label: &str) -> Self {
        let temp = tempfile::tempdir().expect("branch tempdir");
        let source = temp.path().join("source.mp4");
        make_source_video(&source);
        let (frames, rate) = probe_video_frames_and_rate(&source);
        assert_eq!(frames, 50, "{label}: synthetic source must have 50 frames");
        assert_eq!(rate, "25/1", "{label}: synthetic source must be 25fps");
        assert_eq!(probe_audio_codec(&source), "aac", "{label}: synthetic source must contain aac audio");
        let source_bytes = fs::read(&source).expect("read synthetic source");
        assert!(!source_bytes.is_empty());
        let media = temp.path().join("media");
        fs::create_dir_all(&media).expect("empty media dir before server start");
        let data = temp.path().join("data");
        Self { _temp: temp, source, media, data, source_bytes }
    }

    fn folder(&self) -> String {
        let canonical = self.media.canonicalize().expect("canonical media folder");
        canonical.to_str().expect("utf8 media folder").to_string()
    }

    fn copy_clip_into_media(&self) -> PathBuf {
        let target = self.media.join("clip.mp4");
        fs::copy(&self.source, &target).expect("copy clip.mp4 into bound media dir");
        target
    }

    fn check_files_intact(&self, checks: &mut Checks, context: &str) {
        let source_now = fs::read(&self.source).ok();
        checks.check(
            source_now.as_deref() == Some(self.source_bytes.as_slice()),
            format!("{context}: synthetic source bytes changed"),
        );
        let clip_now = fs::read(self.media.join("clip.mp4")).ok();
        checks.check(
            clip_now.as_deref() == Some(self.source_bytes.as_slice()),
            format!("{context}: workspace clip.mp4 bytes changed after import/edits"),
        );
    }
}

struct V1Info {
    project_id: Uuid,
    asset_id: Uuid,
    v1_id: Uuid,
    folder: String,
}

// ---------------------------------------------------------------------------
// Checks + manifest assertions
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Checks {
    failures: Vec<String>,
}

impl Checks {
    fn check(&mut self, condition: bool, message: impl Into<String>) {
        if !condition {
            self.failures.push(message.into());
        }
    }

    fn fail(&mut self, message: impl Into<String>) {
        self.failures.push(message.into());
    }

    fn require<T>(&mut self, result: Result<T, String>, what: &str) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                self.failures.push(format!("{what}: {error}"));
                None
            }
        }
    }

    fn assert_empty(self, context: &str) {
        if !self.failures.is_empty() {
            panic!(
                "{context}: 目标断言失败（{} 项）:\n- {}",
                self.failures.len(),
                self.failures.join("\n- ")
            );
        }
    }
}

fn must_ok(reply: ToolReply, what: &str) -> Value {
    reply.expect_ok(what).unwrap_or_else(|error| panic!("{error}"))
}

fn manifest_path(data: &Path, project_id: Uuid) -> PathBuf {
    data.join("projects").join(project_id.to_string()).join("project.json")
}

fn read_manifest(data: &Path, project_id: Uuid) -> Value {
    let path = manifest_path(data, project_id);
    let bytes = fs::read(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_slice(&bytes).unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

fn revision_dir_names(data: &Path, project_id: Uuid) -> BTreeSet<String> {
    let root = data.join("projects").join(project_id.to_string()).join("revisions");
    let Ok(entries) = fs::read_dir(&root) else {
        return BTreeSet::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect()
}

fn manifest_revision(manifest: &Value, number: usize) -> Option<&Value> {
    manifest["revisions"]
        .as_array()?
        .iter()
        .find(|revision| revision["number"].as_u64() == Some(number as u64))
}

fn turn_count(manifest: &Value) -> usize {
    manifest["turns"].as_array().map_or(0, Vec::len)
}

#[allow(clippy::too_many_arguments)]
fn check_revision_manifest(
    checks: &mut Checks,
    manifest: &Value,
    number: usize,
    expected_id: Uuid,
    expected_parent: Option<Uuid>,
    expected_frames: i64,
    expected_ranges: &[(i64, i64)],
    expected_asset: Uuid,
    context: &str,
) {
    let Some(revision) = manifest_revision(manifest, number) else {
        checks.fail(format!(
            "{context}: project.json 缺少 v{number}: {}",
            clip_text(&manifest["revisions"].to_string(), 500)
        ));
        return;
    };
    let id_text = revision["id"].as_str().unwrap_or("");
    checks.check(
        id_text.parse::<Uuid>().ok() == Some(expected_id),
        format!("{context}: v{number} UUID 期望 {expected_id}, 实际 {id_text:?}"),
    );
    let parent_value = &revision["parent"];
    let actual_parent: Option<Uuid> = parent_value.as_str().and_then(|raw| raw.parse::<Uuid>().ok());
    checks.check(
        parent_value.is_null() || actual_parent.is_some(),
        format!("{context}: v{number} parent 不是合法 UUID 或 null: {parent_value}"),
    );
    checks.check(
        actual_parent == expected_parent,
        format!("{context}: v{number} parent 期望 {expected_parent:?}, 实际 {actual_parent:?}"),
    );
    checks.check(
        revision["frames"].as_i64() == Some(expected_frames),
        format!("{context}: v{number} 总帧期望 {expected_frames}, 实际 {}", revision["frames"]),
    );
    checks.check(
        revision["rate"]["num"].as_i64() == Some(25) && revision["rate"]["den"].as_i64() == Some(1),
        format!("{context}: v{number} rate 期望 25/1, 实际 {}", revision["rate"]),
    );
    checks.check(
        revision["width"].as_u64() == Some(160) && revision["height"].as_u64() == Some(90),
        format!(
            "{context}: v{number} 尺寸期望 160x90, 实际 {}x{}",
            revision["width"], revision["height"]
        ),
    );
    let Some(clips) = revision["clips"].as_array() else {
        checks.fail(format!("{context}: v{number} 缺少 clips 数组"));
        return;
    };
    checks.check(
        clips.len() == expected_ranges.len(),
        format!(
            "{context}: v{number} 片段数期望 {}, 实际 {}",
            expected_ranges.len(),
            clips.len()
        ),
    );
    let mut timeline_frame = 0i64;
    for (index, expected_range) in expected_ranges.iter().enumerate() {
        let Some(clip) = clips.get(index) else {
            break;
        };
        let clip_id = clip["id"].as_str().and_then(|raw| raw.parse::<Uuid>().ok());
        checks.check(
            clip_id.is_some(),
            format!("{context}: v{number} clip#{index} id 不是 UUID: {}", clip["id"]),
        );
        let asset_id = clip["asset_id"].as_str().and_then(|raw| raw.parse::<Uuid>().ok());
        checks.check(
            asset_id == Some(expected_asset),
            format!(
                "{context}: v{number} clip#{index} asset_id 期望 {expected_asset}, 实际 {}",
                clip["asset_id"]
            ),
        );
        let in_frame = clip["in_frame"].as_i64().unwrap_or(i64::MIN);
        let out_frame = clip["out_frame"].as_i64().unwrap_or(i64::MIN);
        let start_frame = clip["start_frame"].as_i64().unwrap_or(i64::MIN);
        checks.check(
            (in_frame, out_frame) == *expected_range,
            format!(
                "{context}: v{number} clip#{index} 源范围期望 [{},{}), 实际 [{in_frame},{out_frame})",
                expected_range.0, expected_range.1
            ),
        );
        checks.check(
            start_frame == timeline_frame,
            format!(
                "{context}: v{number} clip#{index} start_frame 期望 {timeline_frame}, 实际 {start_frame}"
            ),
        );
        timeline_frame += (out_frame - in_frame).max(0);
    }
    checks.check(
        timeline_frame == expected_frames,
        format!("{context}: v{number} 片段合计期望 {expected_frames}, 实际 {timeline_frame}"),
    );
}

#[allow(clippy::too_many_arguments)]
fn check_manifest_overall(
    checks: &mut Checks,
    manifest: &Value,
    data: &Path,
    expected_project: Uuid,
    expected_asset: Uuid,
    expected_revision_ids: &[Uuid],
    expected_current: Option<Uuid>,
    context: &str,
) {
    checks.check(
        manifest["id"] == json!(expected_project.to_string()),
        format!(
            "{context}: project.json id 期望 {expected_project}, 实际 {}",
            manifest["id"]
        ),
    );
    let revisions = manifest["revisions"].as_array();
    checks.check(
        revisions.is_some(),
        format!("{context}: project.json 缺少 revisions 数组"),
    );
    if let Some(revisions) = revisions {
        checks.check(
            revisions.len() == expected_revision_ids.len(),
            format!(
                "{context}: 实际版本数期望 {}, 实际 {}",
                expected_revision_ids.len(),
                revisions.len()
            ),
        );
        let actual_ids: Vec<Uuid> = revisions
            .iter()
            .filter_map(|revision| revision["id"].as_str().and_then(|raw| raw.parse::<Uuid>().ok()))
            .collect();
        let actual_set: BTreeSet<Uuid> = actual_ids.iter().copied().collect();
        let expected_set: BTreeSet<Uuid> = expected_revision_ids.iter().copied().collect();
        checks.check(
            actual_ids.len() == revisions.len(),
            format!("{context}: 存在无法解析为 UUID 的 revision id"),
        );
        checks.check(
            actual_set.len() == actual_ids.len(),
            format!("{context}: revision UUID 重复: {actual_ids:?}"),
        );
        checks.check(
            actual_set == expected_set,
            format!(
                "{context}: revision UUID 集合期望 {:?}, 实际 {:?}",
                expected_set, actual_set
            ),
        );
    }
    let current_ok = match expected_current {
        Some(id) => manifest["current"].as_str().and_then(|raw| raw.parse::<Uuid>().ok()) == Some(id),
        None => manifest["current"].is_null(),
    };
    checks.check(
        current_ok,
        format!(
            "{context}: current 期望 {:?}, 实际 {}",
            expected_current.map(|id| id.to_string()),
            manifest["current"]
        ),
    );
    let asset_ok = manifest["assets"].as_array().is_some_and(|assets| {
        assets.len() == 1
            && assets[0]["id"] == json!(expected_asset.to_string())
            && assets[0]["frames"] == json!(50)
            && assets[0]["has_audio"] == json!(true)
            && assets[0]["width"] == json!(160)
            && assets[0]["height"] == json!(90)
    });
    checks.check(
        asset_ok,
        format!("{context}: assets 期望单个 50 帧 160x90 含音频的 a1, 实际 {}", manifest["assets"]),
    );
    let actual_dirs = revision_dir_names(data, expected_project);
    let expected_dirs: BTreeSet<String> = expected_revision_ids.iter().map(Uuid::to_string).collect();
    checks.check(
        actual_dirs == expected_dirs,
        format!(
            "{context}: revisions 目录期望 {:?}, 实际 {:?}",
            expected_dirs, actual_dirs
        ),
    );
}

fn check_preview_payload(
    checks: &mut Checks,
    payload: &Value,
    expected_id: Uuid,
    expected_number: usize,
    expected_frames: i64,
    context: &str,
) {
    checks.check(payload["ok"] == json!(true), format!("{context}: preview ok != true"));
    checks.check(
        payload["action"] == json!("preview"),
        format!("{context}: preview action 字段异常: {}", payload["action"]),
    );
    let result = &payload["result"];
    checks.check(
        result["version"]["id"] == json!(expected_id.to_string()),
        format!(
            "{context}: preview version.id 期望 {expected_id}, 实际 {}",
            result["version"]["id"]
        ),
    );
    checks.check(
        result["version"]["number"].as_u64() == Some(expected_number as u64),
        format!(
            "{context}: preview version.number 期望 {expected_number}, 实际 {}",
            result["version"]["number"]
        ),
    );
    checks.check(
        result["frames"].as_i64() == Some(expected_frames),
        format!("{context}: preview frames 期望 {expected_frames}, 实际 {}", result["frames"]),
    );
    checks.check(
        result["rate"]["num"].as_i64() == Some(25) && result["rate"]["den"].as_i64() == Some(1),
        format!("{context}: preview rate 期望 25/1, 实际 {}", result["rate"]),
    );
    checks.check(
        result["preview_status"]["state"] == json!("playable"),
        format!(
            "{context}: preview_status 期望 playable, 实际 {}",
            result["preview_status"]
        ),
    );
    match result["video_path"].as_str() {
        Some(raw_path) => {
            let path = Path::new(raw_path);
            let metadata = fs::metadata(path).ok();
            checks.check(
                metadata.as_ref().is_some_and(|meta| meta.is_file() && meta.len() > 0),
                format!("{context}: preview 文件不可用: {raw_path}"),
            );
            if let Some(metadata) = metadata {
                checks.check(
                    result["size_bytes"].as_u64() == Some(metadata.len()),
                    format!(
                        "{context}: preview size_bytes 期望 {}, 实际 {}",
                        metadata.len(),
                        result["size_bytes"]
                    ),
                );
            }
        }
        None => checks.fail(format!("{context}: preview 缺少 video_path: {result}")),
    }
}

fn check_preview_panicking(payload: &Value, expected_id: Uuid, expected_number: usize, expected_frames: i64, context: &str) {
    let mut checks = Checks::default();
    check_preview_payload(&mut checks, payload, expected_id, expected_number, expected_frames, context);
    checks.assert_empty(context);
}

// ---------------------------------------------------------------------------
// Shared R01 setup: open empty media, copy+import clip, create v1 = 50 frames
// ---------------------------------------------------------------------------

fn setup_v1(client: &mut RpcClient, branch: &Branch) -> V1Info {
    let folder = branch.folder();
    let open = must_ok(
        client.project_task(&folder, "open", None, false),
        "open empty media workspace",
    );
    let project_id = Uuid::parse_str(
        open["project"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("open response missing project.id: {open}")),
    )
    .expect("project.id UUID");
    assert_eq!(open["project"]["created"], json!(true), "fresh workspace must create a project");
    assert_eq!(open["project"]["version_count"], json!(0), "opened project must have no versions");
    assert!(
        open["project"]["current_revision"].is_null(),
        "opened project current_revision must be null"
    );
    assert_eq!(open["action"], json!("open"));

    // VERIFY R01: place the clip into the bound workspace only after open.
    branch.copy_clip_into_media();
    let imported = must_ok(
        client.project_task(
            &folder,
            "import",
            Some(json!({"kind": "video", "path": "clip.mp4"})),
            false,
        ),
        "import clip.mp4",
    );
    assert_eq!(imported["action"], json!("import"));
    assert_eq!(imported["result"]["kind"], json!("video"));
    assert_eq!(imported["result"]["alias"], json!("a1"));
    assert_eq!(imported["result"]["asset"]["frames"], json!(50));
    assert_eq!(imported["result"]["asset"]["width"], json!(160));
    assert_eq!(imported["result"]["asset"]["height"], json!(90));
    assert_eq!(imported["result"]["asset"]["has_audio"], json!(true));
    let asset_id = Uuid::parse_str(
        imported["result"]["asset_id"]
            .as_str()
            .unwrap_or_else(|| panic!("import response missing asset_id: {imported}")),
    )
    .expect("asset UUID");

    let v1_reply = must_ok(
        client.project_task(
            &folder,
            "apply_edit",
            Some(json!({
                "expected_revision": null,
                "operations": [
                    {"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 50}
                ],
                "proof": "none",
                "compact": true
            })),
            false,
        ),
        "create v1 with explicit null parent",
    );
    assert_eq!(v1_reply["action"], json!("apply_edit"));
    assert_eq!(v1_reply["ok"], json!(true));
    assert_eq!(v1_reply["project"]["id"], json!(project_id.to_string()));
    assert_eq!(v1_reply["project"]["current_revision"]["number"], json!(1));
    assert_eq!(v1_reply["project"]["version_count"], json!(1));
    let v1_id = Uuid::parse_str(
        v1_reply["project"]["current_revision"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("v1 response missing revision id: {v1_reply}")),
    )
    .expect("v1 UUID");

    let preview_v1 = must_ok(
        client.project_task(&folder, "preview", Some(json!({"version": "v1"})), false),
        "preview v1",
    );
    check_preview_panicking(&preview_v1, v1_id, 1, 50, "v1 preview");

    V1Info { project_id, asset_id, v1_id, folder }
}

fn delete_range_input(expected_revision: Value) -> Value {
    json!({
        "expected_revision": expected_revision,
        "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
        "proof": "none",
        "compact": true
    })
}

fn fixed_request_input(project_id: Uuid, expected_revision: Value, request_id: &str, end_frame: i64) -> Value {
    json!({
        "project_id": project_id.to_string(),
        "expected_revision": expected_revision,
        "request_id": request_id,
        "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": end_frame}],
        "proof": "none",
        "compact": true
    })
}

fn check_commit(
    checks: &mut Checks,
    payload: &Value,
    request_id: &str,
    expected_revision_id: Uuid,
    expected_revision_number: usize,
    expected_replayed: bool,
    context: &str,
) {
    let commit = &payload["commit"];
    checks.check(
        commit.is_object(),
        format!("{context}: 成功信封缺少 commit 凭据: {}", clip_text(&payload.to_string(), 900)),
    );
    checks.check(
        commit["request_id"] == json!(request_id),
        format!("{context}: commit.request_id 期望 {request_id}, 实际 {}", commit["request_id"]),
    );
    checks.check(
        commit["committed"] == json!(true),
        format!("{context}: commit.committed 期望 true, 实际 {}", commit["committed"]),
    );
    checks.check(
        commit["revision_id"] == json!(expected_revision_id.to_string()),
        format!(
            "{context}: commit.revision_id 期望 {expected_revision_id}, 实际 {}",
            commit["revision_id"]
        ),
    );
    checks.check(
        commit["revision_number"].as_u64() == Some(expected_revision_number as u64),
        format!(
            "{context}: commit.revision_number 期望 {expected_revision_number}, 实际 {}",
            commit["revision_number"]
        ),
    );
    checks.check(
        commit["replayed"] == json!(expected_replayed),
        format!(
            "{context}: commit.replayed 期望 {expected_replayed}, 实际 {}",
            commit["replayed"]
        ),
    );
    checks.check(
        commit["preview_state"] == json!("playable"),
        format!("{context}: commit.preview_state 期望 playable, 实际 {}", commit["preview_state"]),
    );
}

// ---------------------------------------------------------------------------
// R01: `current` floating parent (baseline 50 -> 45 -> 40; target rejects)
// ---------------------------------------------------------------------------

#[test]
fn current_parent_reproduces_duplicate_and_must_be_rejected_after_lost_response_restart() {
    let branch = Branch::new("current-branch");
    let mut client = RpcClient::spawn(&branch.data, "current-branch-session1");
    client.initialize();
    let info = setup_v1(&mut client, &branch);
    let folder = info.folder.clone();

    // K1 rejects every floating `current` alias before any write. Establish the
    // same v2 (45 frames, clips source [0,10) + [15,50)) with a fixed explicit
    // parent, then send the legacy `current` retry after a lost response and
    // restart; all original assertions below are unchanged.
    let first = must_ok(
        client.project_task(&folder, "apply_edit", Some(delete_range_input(json!("v1"))), false),
        "first explicit v1 delete (v1 -> v2)",
    );
    let v2_id = Uuid::parse_str(
        first["project"]["current_revision"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("v2 response missing revision id: {first}")),
    )
    .expect("v2 UUID");
    assert_eq!(first["project"]["current_revision"]["number"], json!(2));
    assert_eq!(first["project"]["version_count"], json!(2));
    let finished_first = client.finish();
    finished_first.assert_clean_ok();

    // Restart on the same data dir with the identical business parameters and a
    // new JSON-RPC id (new process starts at id 1).
    let mut restarted = RpcClient::spawn(&branch.data, "current-branch-session2");
    restarted.initialize();
    let second = restarted.project_task(&folder, "apply_edit", Some(delete_range_input(json!("current"))), false);
    let preview_v2 = restarted
        .project_task(&folder, "preview", Some(json!({"version": "v2"})), false)
        .expect_ok("preview v2 after current retry");
    let preview_current = restarted
        .project_task(&folder, "preview", Some(json!({"version": "current"})), false)
        .expect_ok("preview current after current retry");
    let finished_second = restarted.finish();
    finished_second.assert_clean_ok();

    let manifest = read_manifest(&branch.data, info.project_id);
    let mut checks = Checks::default();
    checks.check(
        second.is_clear_rejection(),
        format!(
            "目标：已存在 v2(45帧) 后，重启重发 expected_revision=\"current\" 必须在写入前明确拒绝；实际 {}（基线缺口应复现 50->45->40）",
            second.describe()
        ),
    );
    check_manifest_overall(
        &mut checks,
        &manifest,
        &branch.data,
        info.project_id,
        info.asset_id,
        &[info.v1_id, v2_id],
        Some(v2_id),
        "current branch after restart retry",
    );
    check_revision_manifest(
        &mut checks,
        &manifest,
        1,
        info.v1_id,
        None,
        50,
        &[(0, 50)],
        info.asset_id,
        "current branch after restart retry",
    );
    check_revision_manifest(
        &mut checks,
        &manifest,
        2,
        v2_id,
        Some(info.v1_id),
        45,
        &[(0, 10), (15, 50)],
        info.asset_id,
        "current branch after restart retry",
    );
    match preview_v2 {
        Ok(payload) => check_preview_payload(&mut checks, &payload, v2_id, 2, 45, "current branch v2 preview"),
        Err(error) => checks.fail(format!("current branch v2 preview: {error}")),
    }
    match preview_current {
        Ok(payload) => check_preview_payload(
            &mut checks,
            &payload,
            v2_id,
            2,
            45,
            "current branch current preview after retry",
        ),
        Err(error) => checks.fail(format!("current branch current preview after retry: {error}")),
    }
    branch.check_files_intact(&mut checks, "current branch");
    checks.assert_empty("R01 current branch");
}

// ---------------------------------------------------------------------------
// R01: explicit v1 parent (baseline already rejects; must stay preserved)
// ---------------------------------------------------------------------------

#[test]
fn explicit_v1_parent_is_rejected_after_lost_response_restart_without_new_version() {
    let branch = Branch::new("v1-branch");
    let mut client = RpcClient::spawn(&branch.data, "v1-branch-session1");
    client.initialize();
    let info = setup_v1(&mut client, &branch);
    let folder = info.folder.clone();

    let first = must_ok(
        client.project_task(&folder, "apply_edit", Some(delete_range_input(json!("v1"))), false),
        "first explicit v1 delete (v1 -> v2)",
    );
    let v2_id = Uuid::parse_str(
        first["project"]["current_revision"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("v2 response missing revision id: {first}")),
    )
    .expect("v2 UUID");
    assert_eq!(first["project"]["current_revision"]["number"], json!(2));
    assert_eq!(first["project"]["version_count"], json!(2));
    let finished_first = client.finish();
    finished_first.assert_clean_ok();

    let mut restarted = RpcClient::spawn(&branch.data, "v1-branch-session2");
    restarted.initialize();
    let second = restarted.project_task(&folder, "apply_edit", Some(delete_range_input(json!("v1"))), false);
    let preview_v2 = restarted
        .project_task(&folder, "preview", Some(json!({"version": "v2"})), false)
        .expect_ok("preview v2 after stale v1 retry");
    let preview_current = restarted
        .project_task(&folder, "preview", Some(json!({"version": "current"})), false)
        .expect_ok("preview current after stale v1 retry");
    let finished_second = restarted.finish();
    finished_second.assert_clean_ok();

    let manifest = read_manifest(&branch.data, info.project_id);
    let mut checks = Checks::default();
    checks.check(
        second.is_clear_rejection(),
        format!(
            "目标：显式 expected_revision=\"v1\" 在 v2 已提交后重发必须拒绝；实际 {}",
            second.describe()
        ),
    );
    check_manifest_overall(
        &mut checks,
        &manifest,
        &branch.data,
        info.project_id,
        info.asset_id,
        &[info.v1_id, v2_id],
        Some(v2_id),
        "explicit v1 branch after restart retry",
    );
    check_revision_manifest(
        &mut checks,
        &manifest,
        1,
        info.v1_id,
        None,
        50,
        &[(0, 50)],
        info.asset_id,
        "explicit v1 branch after restart retry",
    );
    check_revision_manifest(
        &mut checks,
        &manifest,
        2,
        v2_id,
        Some(info.v1_id),
        45,
        &[(0, 10), (15, 50)],
        info.asset_id,
        "explicit v1 branch after restart retry",
    );
    match preview_v2 {
        Ok(payload) => check_preview_payload(&mut checks, &payload, v2_id, 2, 45, "explicit v1 branch v2 preview"),
        Err(error) => checks.fail(format!("explicit v1 branch v2 preview: {error}")),
    }
    match preview_current {
        Ok(payload) => check_preview_payload(
            &mut checks,
            &payload,
            v2_id,
            2,
            45,
            "explicit v1 branch current preview after retry",
        ),
        Err(error) => checks.fail(format!("explicit v1 branch current preview after retry: {error}")),
    }
    branch.check_files_intact(&mut checks, "explicit v1 branch");
    checks.assert_empty("R01 explicit v1 branch");
}

// ---------------------------------------------------------------------------
// R01/R02.1: fixed request_id replay after lost response + restart
// ---------------------------------------------------------------------------

#[test]
fn fixed_request_id_replay_after_restart_returns_original_v2_without_new_turn_or_version() {
    let branch = Branch::new("request-id-replay");
    let mut client = RpcClient::spawn(&branch.data, "request-id-replay-session1");
    client.initialize();
    let info = setup_v1(&mut client, &branch);
    let folder = info.folder.clone();
    let request_id = "retry-cut-001";
    let input = fixed_request_input(info.project_id, json!("v1"), request_id, 15);

    let mut checks = Checks::default();
    let first_reply = client.project_task(&folder, "apply_edit", Some(input.clone()), false);
    let first_payload = checks.require(first_reply.expect_ok("first fixed request_id edit (v1 -> v2)"), "first request_id edit");
    let mut v2_id = None;
    if let Some(payload) = first_payload {
        v2_id = payload["project"]["current_revision"]["id"]
            .as_str()
            .and_then(|raw| raw.parse::<Uuid>().ok());
        checks.check(
            payload["project"]["current_revision"]["number"] == json!(2) && payload["project"]["version_count"] == json!(2),
            format!(
                "first request_id edit 期望 current v2/version_count 2, 实际 current={} version_count={}",
                payload["project"]["current_revision"], payload["project"]["version_count"]
            ),
        );
        if let Some(id) = v2_id {
            check_commit(&mut checks, &payload, request_id, id, 2, false, "first request_id edit");
        } else {
            checks.fail(format!("first request_id edit missing current revision UUID: {payload}"));
        }
    }
    let finished_first = client.finish();
    finished_first.assert_clean_ok();

    let manifest_before = read_manifest(&branch.data, info.project_id);
    let manifest_v2_id = manifest_before["revisions"]
        .as_array()
        .and_then(|revisions| revisions.iter().find(|rev| rev["number"] == json!(2)))
        .and_then(|rev| rev["id"].as_str())
        .and_then(|raw| raw.parse::<Uuid>().ok());
    if v2_id.is_none() {
        v2_id = manifest_v2_id;
    }
    let turns_before_retry = turn_count(&manifest_before);

    let mut replayed_preview = None;
    if let Some(v2_id) = v2_id {
        let mut restarted = RpcClient::spawn(&branch.data, "request-id-replay-session2");
        restarted.initialize();
        let replay_reply = restarted.project_task(&folder, "apply_edit", Some(input), false);
        let replay_payload = checks.require(
            replay_reply.expect_ok("replay same request_id after restart"),
            "request_id replay after restart",
        );
        replayed_preview = checks.require(
            restarted
                .project_task(&folder, "preview", Some(json!({"version": "v2"})), false)
                .expect_ok("preview v2 after request_id replay"),
            "request_id replay preview v2",
        );
        let finished_second = restarted.finish();
        finished_second.assert_clean_ok();
        if let Some(payload) = &replay_payload {
            check_commit(
                &mut checks,
                payload,
                request_id,
                v2_id,
                2,
                true,
                "replayed request_id after restart",
            );
            checks.check(
                payload["project"]["current_revision"]["id"] == json!(v2_id.to_string())
                    && payload["project"]["current_revision"]["number"] == json!(2)
                    && payload["project"]["version_count"] == json!(2),
                format!(
                    "重放后 current 必须仍为原 v2/版本数 2, 实际 current={} version_count={}",
                    payload["project"]["current_revision"], payload["project"]["version_count"]
                ),
            );
        }
    }

    let manifest_after = read_manifest(&branch.data, info.project_id);
    if let Some(v2_id) = v2_id {
        check_manifest_overall(
            &mut checks,
            &manifest_after,
            &branch.data,
            info.project_id,
            info.asset_id,
            &[info.v1_id, v2_id],
            Some(v2_id),
            "request_id replay after restart",
        );
        check_revision_manifest(
            &mut checks,
            &manifest_after,
            1,
            info.v1_id,
            None,
            50,
            &[(0, 50)],
            info.asset_id,
            "request_id replay after restart",
        );
        check_revision_manifest(
            &mut checks,
            &manifest_after,
            2,
            v2_id,
            Some(info.v1_id),
            45,
            &[(0, 10), (15, 50)],
            info.asset_id,
            "request_id replay after restart",
        );
        checks.check(
            manifest_after["revisions"] == manifest_before["revisions"],
            "重放不得改写既有 revisions（含 UUID/parent/clips/turn_id）",
        );
        checks.check(
            manifest_after["current"] == manifest_before["current"],
            format!(
                "重放不得移动 current 游标：前 {} 后 {}",
                manifest_before["current"], manifest_after["current"]
            ),
        );
        checks.check(
            turn_count(&manifest_after) == turns_before_retry,
            format!(
                "重放不得新建 turn：前 {} 后 {}",
                turns_before_retry,
                turn_count(&manifest_after)
            ),
        );
        if let Some(payload) = replayed_preview {
            check_preview_payload(&mut checks, &payload, v2_id, 2, 45, "request_id replay preview v2");
        }
    }
    branch.check_files_intact(&mut checks, "request_id replay");
    checks.assert_empty("R01/R02.1 fixed request_id replay");
}

// ---------------------------------------------------------------------------
// R02.3: same request_id, different content or different parent
// ---------------------------------------------------------------------------

#[test]
fn same_request_id_with_changed_content_or_parent_is_rejected_without_versions() {
    let branch = Branch::new("request-conflict");
    let mut client = RpcClient::spawn(&branch.data, "request-conflict-session");
    client.initialize();
    let info = setup_v1(&mut client, &branch);
    let folder = info.folder.clone();
    let request_id = "retry-cut-conflict";

    let mut checks = Checks::default();
    let first_reply = client.project_task(
        &folder,
        "apply_edit",
        Some(fixed_request_input(info.project_id, json!("v1"), request_id, 15)),
        false,
    );
    let Some(first) = checks.require(first_reply.expect_ok("seed committed request_id"), "seed committed request_id") else {
        let finished = client.finish();
        finished.assert_clean_ok();
        checks.assert_empty("R02.3 same request_id conflict");
        unreachable!();
    };
    let v2_id = Uuid::parse_str(
        first["project"]["current_revision"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("v2 missing id: {first}")),
    )
    .expect("v2 UUID");
    let manifest_seeded = read_manifest(&branch.data, info.project_id);

    // Same request_id, changed deletion endpoint [10,16) instead of [10,15).
    let changed_content = client.project_task(
        &folder,
        "apply_edit",
        Some(fixed_request_input(info.project_id, json!("v1"), request_id, 16)),
        false,
    );
    checks.require(
        changed_content.expect_structured_error(&["request_conflict"], "same request_id changed content"),
        "same request_id changed content",
    );

    // Same request_id and content, but changed parent v2 instead of v1.
    let changed_parent = client.project_task(
        &folder,
        "apply_edit",
        Some(fixed_request_input(
            info.project_id,
            json!(v2_id.to_string()),
            request_id,
            15,
        )),
        false,
    );
    checks.require(
        changed_parent.expect_structured_error(&["request_conflict"], "same request_id changed parent"),
        "same request_id changed parent",
    );

    let preview_current = checks.require(
        client
            .project_task(&folder, "preview", Some(json!({"version": "current"})), false)
            .expect_ok("preview current after request conflicts"),
        "preview current after request conflicts",
    );
    let finished = client.finish();
    finished.assert_clean_ok();

    let manifest = read_manifest(&branch.data, info.project_id);
    check_manifest_overall(
        &mut checks,
        &manifest,
        &branch.data,
        info.project_id,
        info.asset_id,
        &[info.v1_id, v2_id],
        Some(v2_id),
        "same request_id conflicts",
    );
    check_revision_manifest(
        &mut checks,
        &manifest,
        1,
        info.v1_id,
        None,
        50,
        &[(0, 50)],
        info.asset_id,
        "same request_id conflicts",
    );
    check_revision_manifest(
        &mut checks,
        &manifest,
        2,
        v2_id,
        Some(info.v1_id),
        45,
        &[(0, 10), (15, 50)],
        info.asset_id,
        "same request_id conflicts",
    );
    checks.check(
        manifest["revisions"] == manifest_seeded["revisions"] && manifest["current"] == manifest_seeded["current"],
        "同号冲突不得改写 revisions 或 current",
    );
    checks.check(
        turn_count(&manifest) == turn_count(&manifest_seeded),
        format!(
            "同号冲突不得新建 turn：前 {} 后 {}",
            turn_count(&manifest_seeded),
            turn_count(&manifest)
        ),
    );
    if let Some(payload) = preview_current {
        check_preview_payload(&mut checks, &payload, v2_id, 2, 45, "request-conflict current preview");
    }
    branch.check_files_intact(&mut checks, "request-conflict");
    checks.assert_empty("R02.3 same request_id conflict");
}

// ---------------------------------------------------------------------------
// R02.3/R02.4: new request_id against stale parent v1 after v2 committed
// ---------------------------------------------------------------------------

#[test]
fn new_request_id_with_stale_parent_is_rejected_without_versions() {
    let branch = Branch::new("stale-parent");
    let mut client = RpcClient::spawn(&branch.data, "stale-parent-session");
    client.initialize();
    let info = setup_v1(&mut client, &branch);
    let folder = info.folder.clone();

    let mut checks = Checks::default();
    let first_reply = client.project_task(
        &folder,
        "apply_edit",
        Some(fixed_request_input(info.project_id, json!("v1"), "retry-cut-p", 15)),
        false,
    );
    let Some(first) = checks.require(first_reply.expect_ok("seed v2 with request P"), "seed v2 with request P") else {
        let finished = client.finish();
        finished.assert_clean_ok();
        checks.assert_empty("R02.3 stale parent new request_id");
        unreachable!();
    };
    let v2_id = Uuid::parse_str(
        first["project"]["current_revision"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("v2 missing id: {first}")),
    )
    .expect("v2 UUID");
    let manifest_seeded = read_manifest(&branch.data, info.project_id);

    // Brand new request Q, still based on stale parent v1.
    let stale = client.project_task(
        &folder,
        "apply_edit",
        Some(fixed_request_input(info.project_id, json!("v1"), "retry-cut-q", 15)),
        false,
    );
    checks.require(
        stale.expect_structured_error(&["parent_conflict"], "new request_id with stale v1 parent"),
        "new request_id with stale parent",
    );
    let preview_current = checks.require(
        client
            .project_task(&folder, "preview", Some(json!({"version": "current"})), false)
            .expect_ok("preview current after stale parent"),
        "preview current after stale parent",
    );
    let finished = client.finish();
    finished.assert_clean_ok();

    let manifest = read_manifest(&branch.data, info.project_id);
    check_manifest_overall(
        &mut checks,
        &manifest,
        &branch.data,
        info.project_id,
        info.asset_id,
        &[info.v1_id, v2_id],
        Some(v2_id),
        "new request_id stale parent",
    );
    check_revision_manifest(
        &mut checks,
        &manifest,
        1,
        info.v1_id,
        None,
        50,
        &[(0, 50)],
        info.asset_id,
        "new request_id stale parent",
    );
    check_revision_manifest(
        &mut checks,
        &manifest,
        2,
        v2_id,
        Some(info.v1_id),
        45,
        &[(0, 10), (15, 50)],
        info.asset_id,
        "new request_id stale parent",
    );
    checks.check(
        manifest["revisions"] == manifest_seeded["revisions"] && manifest["current"] == manifest_seeded["current"],
        "新号旧父版拒绝后不得改写 revisions 或 current",
    );
    checks.check(
        turn_count(&manifest) == turn_count(&manifest_seeded),
        "新号旧父版拒绝不得新建 turn",
    );
    if let Some(payload) = preview_current {
        check_preview_payload(&mut checks, &payload, v2_id, 2, 45, "stale-parent current preview");
    }
    branch.check_files_intact(&mut checks, "stale-parent");
    checks.assert_empty("R02.3 stale parent new request_id");
}

// ---------------------------------------------------------------------------
// R02.2/job=true: async submit, poll to completion, then retry same request_id
// ---------------------------------------------------------------------------

#[test]
fn async_job_poll_then_fixed_request_retry_returns_original_v2() {
    let branch = Branch::new("async-retry");
    let mut client = RpcClient::spawn(&branch.data, "async-retry-session");
    client.initialize();
    let info = setup_v1(&mut client, &branch);
    let folder = info.folder.clone();
    let request_id = "retry-cut-async";
    let input = fixed_request_input(info.project_id, json!("v1"), request_id, 15);

    let mut checks = Checks::default();
    let submit_reply = client.project_task(&folder, "apply_edit", Some(input.clone()), true);
    let submit = checks.require(submit_reply.expect_ok("async apply_edit submit"), "async apply_edit submit");
    let mut terminal = None;
    if let Some(submit) = submit {
        checks.check(
            submit["ok"] == json!(true) && submit["command"] == json!("project.task"),
            format!("异步提交信封异常: {submit}"),
        );
        let job_id = submit["job_id"].as_str().unwrap_or("").to_string();
        checks.check(
            job_id.parse::<Uuid>().is_ok(),
            format!("异步提交缺少合法 job_id: {submit}"),
        );
        checks.check(
            matches!(submit["state"].as_str(), Some("queued" | "running" | "completed")),
            format!("异步提交 state 异常: {}", submit["state"]),
        );
        checks.check(submit["tool"] == json!("project_task"), format!("异步提交 tool 异常: {}", submit["tool"]));
        if !job_id.is_empty() {
            for _ in 0..400 {
                client.ensure_deadline("polling async apply_edit job");
                let status_reply = client.project_task(
                    &folder,
                    "job_status",
                    Some(json!({"job_id": job_id})),
                    false,
                );
                let Some(status) = checks.require(status_reply.expect_ok("async job_status"), "async job_status") else {
                    break;
                };
                let state = status["state"].as_str().unwrap_or("").to_string();
                if matches!(state.as_str(), "completed" | "failed" | "cancelled") {
                    terminal = Some(status);
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            if terminal.is_none() {
                checks.fail("异步 apply_edit 任务在轮询上限内未进入终态");
            }
        }
    }

    let manifest_after_job = read_manifest(&branch.data, info.project_id);
    let v2_id = manifest_after_job["revisions"]
        .as_array()
        .and_then(|revisions| revisions.iter().find(|rev| rev["number"] == json!(2)))
        .and_then(|rev| rev["id"].as_str())
        .and_then(|raw| raw.parse::<Uuid>().ok());
    let turns_before_retry = turn_count(&manifest_after_job);

    if let (Some(status), Some(v2_id)) = (&terminal, v2_id) {
        checks.check(
            status["state"] == json!("completed"),
            format!("异步 apply_edit 期望 completed, 实际 state={} error={}", status["state"], status["error"]),
        );
        checks.check(status["error"].is_null(), format!("completed job error 应为 null: {}", status["error"]));
        let envelope = &status["result"];
        check_commit(&mut checks, envelope, request_id, v2_id, 2, false, "async job completed envelope");
        checks.check(
            envelope["project"]["current_revision"]["id"] == json!(v2_id.to_string())
                && envelope["project"]["current_revision"]["number"] == json!(2)
                && envelope["project"]["version_count"] == json!(2),
            format!(
                "异步完成后 project 期望 v2/2 版, 实际 current={} version_count={}",
                envelope["project"]["current_revision"], envelope["project"]["version_count"]
            ),
        );
    }

    let mut preview_payload = None;
    if let Some(v2_id) = v2_id {
        preview_payload = checks.require(
            client
                .project_task(&folder, "preview", Some(json!({"version": "v2"})), false)
                .expect_ok("preview v2 after async job"),
            "preview v2 after async job",
        );
        let retry_reply = client.project_task(&folder, "apply_edit", Some(input), false);
        let retry_payload = checks.require(retry_reply.expect_ok("sync retry after async completion"), "async retry");
        if let Some(payload) = &retry_payload {
            check_commit(&mut checks, payload, request_id, v2_id, 2, true, "sync retry after async completion");
            checks.check(
                payload["project"]["current_revision"]["id"] == json!(v2_id.to_string())
                    && payload["project"]["current_revision"]["number"] == json!(2)
                    && payload["project"]["version_count"] == json!(2),
                format!(
                    "异步后重试 current 必须仍为 v2/2 版, 实际 current={} version_count={}",
                    payload["project"]["current_revision"], payload["project"]["version_count"]
                ),
            );
        }
    }
    let finished = client.finish();
    finished.assert_clean_ok();

    let manifest_after = read_manifest(&branch.data, info.project_id);
    if let Some(v2_id) = v2_id {
        check_manifest_overall(
            &mut checks,
            &manifest_after,
            &branch.data,
            info.project_id,
            info.asset_id,
            &[info.v1_id, v2_id],
            Some(v2_id),
            "async poll + retry",
        );
        check_revision_manifest(
            &mut checks,
            &manifest_after,
            1,
            info.v1_id,
            None,
            50,
            &[(0, 50)],
            info.asset_id,
            "async poll + retry",
        );
        check_revision_manifest(
            &mut checks,
            &manifest_after,
            2,
            v2_id,
            Some(info.v1_id),
            45,
            &[(0, 10), (15, 50)],
            info.asset_id,
            "async poll + retry",
        );
        checks.check(
            manifest_after["revisions"] == manifest_after_job["revisions"],
            "异步完成后同号重试不得改写 revisions",
        );
        checks.check(
            manifest_after["current"] == manifest_after_job["current"],
            "异步完成后同号重试不得移动 current",
        );
        checks.check(
            turn_count(&manifest_after) == turns_before_retry,
            format!(
                "异步完成后同号重试不得新建 turn：前 {} 后 {}",
                turns_before_retry,
                turn_count(&manifest_after)
            ),
        );
        if let Some(payload) = preview_payload {
            check_preview_payload(&mut checks, &payload, v2_id, 2, 45, "async job preview v2");
        }
    }
    branch.check_files_intact(&mut checks, "async poll + retry");
    checks.assert_empty("async poll + request_id retry");
}

// ---------------------------------------------------------------------------
// R02.5: undo cursor back to v1, then replay P (must return v2, cursor stays v1)
// ---------------------------------------------------------------------------

#[test]
fn replay_request_id_after_undo_to_v1_returns_v2_and_keeps_cursor_v1() {
    let branch = Branch::new("undo-replay");
    let mut client = RpcClient::spawn(&branch.data, "undo-replay-session1");
    client.initialize();
    let info = setup_v1(&mut client, &branch);
    let folder = info.folder.clone();
    let request_id = "retry-cut-undo";
    let input = fixed_request_input(info.project_id, json!("v1"), request_id, 15);

    let mut checks = Checks::default();
    let first_reply = client.project_task(&folder, "apply_edit", Some(input.clone()), false);
    let first = checks.require(first_reply.expect_ok("seed v2 before undo"), "seed v2 before undo");
    let mut v2_id = None;
    if let Some(first) = first {
        v2_id = first["project"]["current_revision"]["id"]
            .as_str()
            .and_then(|raw| raw.parse::<Uuid>().ok());
        if let Some(id) = v2_id {
            check_commit(&mut checks, &first, request_id, id, 2, false, "seed v2 before undo");
        }
    }
    let finished_first = client.finish();
    finished_first.assert_clean_ok();

    let manifest_before_undo = read_manifest(&branch.data, info.project_id);
    if v2_id.is_none() {
        v2_id = manifest_before_undo["revisions"]
            .as_array()
            .and_then(|revisions| revisions.iter().find(|rev| rev["number"] == json!(2)))
            .and_then(|rev| rev["id"].as_str())
            .and_then(|raw| raw.parse::<Uuid>().ok());
    }
    let turns_before_replay = turn_count(&manifest_before_undo);

    let mut preview_v2 = None;
    let mut preview_v1 = None;
    if let Some(v2_id) = v2_id {
        // Simulate existing undo/activate operation (POST /api/projects/{id}/current)
        // while the server is stopped: move the persisted cursor back to v1.
        let path = manifest_path(&branch.data, info.project_id);
        let bytes = fs::read(&path).expect("read project.json for undo");
        let mut project: Value = serde_json::from_slice(&bytes).expect("parse project.json for undo");
        assert_eq!(
            project["current"],
            json!(v2_id.to_string()),
            "precondition: cursor must be v2 before simulated undo"
        );
        project["current"] = json!(info.v1_id.to_string());
        fs::write(&path, serde_json::to_vec_pretty(&project).expect("serialize undone project.json"))
            .expect("persist undone cursor to v1");

        let mut restarted = RpcClient::spawn(&branch.data, "undo-replay-session2");
        restarted.initialize();
        let replay_reply = restarted.project_task(&folder, "apply_edit", Some(input), false);
        let replay_payload = checks.require(
            replay_reply.expect_ok("replay P after undo to v1"),
            "replay after undo",
        );
        preview_v2 = checks.require(
            restarted
                .project_task(&folder, "preview", Some(json!({"version": "v2"})), false)
                .expect_ok("preview v2 after undo replay"),
            "preview v2 after undo replay",
        );
        preview_v1 = checks.require(
            restarted
                .project_task(&folder, "preview", Some(json!({"version": "v1"})), false)
                .expect_ok("preview v1 after undo replay"),
            "preview v1 after undo replay",
        );
        let finished_second = restarted.finish();
        finished_second.assert_clean_ok();
        if let Some(payload) = &replay_payload {
            check_commit(
                &mut checks,
                payload,
                request_id,
                v2_id,
                2,
                true,
                "replay P after undo to v1",
            );
            checks.check(
                payload["project"]["current_revision"]["id"] == json!(info.v1_id.to_string())
                    && payload["project"]["current_revision"]["number"] == json!(1)
                    && payload["project"]["version_count"] == json!(2),
                format!(
                    "撤销到 v1 后重放 P：游标必须保持 v1 且版本数仍 2, 实际 current={} version_count={}",
                    payload["project"]["current_revision"], payload["project"]["version_count"]
                ),
            );
        }
    }

    let manifest_after = read_manifest(&branch.data, info.project_id);
    if let Some(v2_id) = v2_id {
        check_manifest_overall(
            &mut checks,
            &manifest_after,
            &branch.data,
            info.project_id,
            info.asset_id,
            &[info.v1_id, v2_id],
            Some(info.v1_id),
            "undo to v1 + replay P",
        );
        check_revision_manifest(
            &mut checks,
            &manifest_after,
            1,
            info.v1_id,
            None,
            50,
            &[(0, 50)],
            info.asset_id,
            "undo to v1 + replay P",
        );
        check_revision_manifest(
            &mut checks,
            &manifest_after,
            2,
            v2_id,
            Some(info.v1_id),
            45,
            &[(0, 10), (15, 50)],
            info.asset_id,
            "undo to v1 + replay P",
        );
        checks.check(
            manifest_after["revisions"] == manifest_before_undo["revisions"],
            "撤销后重放 P 不得改写/新增 revisions",
        );
        checks.check(
            manifest_after["current"] == json!(info.v1_id.to_string()),
            format!(
                "撤销后重放 P 不得把游标拉回 v2：实际 current={}",
                manifest_after["current"]
            ),
        );
        checks.check(
            turn_count(&manifest_after) == turns_before_replay,
            format!(
                "撤销后重放 P 不得新建 turn：前 {} 后 {}",
                turns_before_replay,
                turn_count(&manifest_after)
            ),
        );
        if let Some(payload) = preview_v2 {
            check_preview_payload(&mut checks, &payload, v2_id, 2, 45, "undo replay preview v2");
        }
        if let Some(payload) = preview_v1 {
            check_preview_payload(&mut checks, &payload, info.v1_id, 1, 50, "undo replay preview v1");
        }
    }
    branch.check_files_intact(&mut checks, "undo-replay");
    checks.assert_empty("R02.5 undo to v1 then replay P");
}

// ---------------------------------------------------------------------------
// R02.6: new request Q cuts v2 -> v3; replaying P still returns v2, cursor v3
// ---------------------------------------------------------------------------

#[test]
fn replay_request_id_after_new_request_creates_v3_returns_v2_and_keeps_cursor_v3() {
    let branch = Branch::new("v3-replay");
    let mut client = RpcClient::spawn(&branch.data, "v3-replay-session");
    client.initialize();
    let info = setup_v1(&mut client, &branch);
    let folder = info.folder.clone();
    let p_request_id = "retry-cut-p";
    let p_input = fixed_request_input(info.project_id, json!("v1"), p_request_id, 15);

    let mut checks = Checks::default();
    let p_reply = client.project_task(&folder, "apply_edit", Some(p_input.clone()), false);
    let p_payload = checks.require(p_reply.expect_ok("seed P -> v2"), "seed P -> v2");
    let mut v2_id = None;
    if let Some(payload) = p_payload {
        v2_id = payload["project"]["current_revision"]["id"]
            .as_str()
            .and_then(|raw| raw.parse::<Uuid>().ok());
        if let Some(id) = v2_id {
            check_commit(&mut checks, &payload, p_request_id, id, 2, false, "seed P -> v2");
        }
    }

    let mut v3_id = None;
    let mut preview_v3 = None;
    let mut preview_v2 = None;
    let mut preview_current = None;
    if let Some(v2_id) = v2_id {
        // Same cut operation but a new request_id and the new parent v2: this is
        // an intentional new edit and must create v3 with 40 frames.
        let q_request_id = "retry-cut-q";
        let q_input = fixed_request_input(
            info.project_id,
            json!(v2_id.to_string()),
            q_request_id,
            15,
        );
        let q_reply = client.project_task(&folder, "apply_edit", Some(q_input), false);
        let q_payload = checks.require(q_reply.expect_ok("new request Q on v2 -> v3"), "new request Q -> v3");
        if let Some(payload) = q_payload {
            v3_id = payload["project"]["current_revision"]["id"]
                .as_str()
                .and_then(|raw| raw.parse::<Uuid>().ok());
            checks.check(
                payload["project"]["current_revision"]["number"] == json!(3)
                    && payload["project"]["version_count"] == json!(3),
                format!(
                    "Q 提交后期望 current v3 / 3 版, 实际 current={} version_count={}",
                    payload["project"]["current_revision"], payload["project"]["version_count"]
                ),
            );
            if let Some(id) = v3_id {
                check_commit(&mut checks, &payload, q_request_id, id, 3, false, "new request Q -> v3");
            } else {
                checks.fail(format!("Q 响应缺少 v3 UUID: {payload}"));
            }
        }
        preview_v3 = checks.require(
            client
                .project_task(&folder, "preview", Some(json!({"version": "v3"})), false)
                .expect_ok("preview v3"),
            "preview v3",
        );
        preview_v2 = checks.require(
            client
                .project_task(&folder, "preview", Some(json!({"version": "v2"})), false)
                .expect_ok("preview v2 while current v3"),
            "preview v2 while current v3",
        );

        // Replay original P after cursor moved to v3: must return historical v2
        // without pulling the cursor back or creating v4.
        let replay_reply = client.project_task(&folder, "apply_edit", Some(p_input), false);
        let replay_payload = checks.require(
            replay_reply.expect_ok("replay P while current is v3"),
            "replay P while current v3",
        );
        if let Some(payload) = replay_payload {
            check_commit(
                &mut checks,
                &payload,
                p_request_id,
                v2_id,
                2,
                true,
                "replay P while current v3",
            );
            checks.check(
                payload["project"]["current_revision"]["id"] == json!(v3_id.map(|id| id.to_string()).unwrap_or_default())
                    && payload["project"]["current_revision"]["number"] == json!(3)
                    && payload["project"]["version_count"] == json!(3),
                format!(
                    "切到 v3 后重放 P：commit 返回历史 v2，但 project.current_revision 必须仍为 v3/3 版, 实际 current={} version_count={}",
                    payload["project"]["current_revision"], payload["project"]["version_count"]
                ),
            );
        }
        preview_current = checks.require(
            client
                .project_task(&folder, "preview", Some(json!({"version": "current"})), false)
                .expect_ok("preview current while v3"),
            "preview current while v3",
        );
    }
    let finished = client.finish();
    finished.assert_clean_ok();

    let manifest = read_manifest(&branch.data, info.project_id);
    if let (Some(v2_id), Some(v3_id)) = (v2_id, v3_id) {
        check_manifest_overall(
            &mut checks,
            &manifest,
            &branch.data,
            info.project_id,
            info.asset_id,
            &[info.v1_id, v2_id, v3_id],
            Some(v3_id),
            "v3 + replay P",
        );
        check_revision_manifest(
            &mut checks,
            &manifest,
            1,
            info.v1_id,
            None,
            50,
            &[(0, 50)],
            info.asset_id,
            "v3 + replay P",
        );
        check_revision_manifest(
            &mut checks,
            &manifest,
            2,
            v2_id,
            Some(info.v1_id),
            45,
            &[(0, 10), (15, 50)],
            info.asset_id,
            "v3 + replay P",
        );
        check_revision_manifest(
            &mut checks,
            &manifest,
            3,
            v3_id,
            Some(v2_id),
            40,
            &[(0, 10), (20, 50)],
            info.asset_id,
            "v3 + replay P",
        );
        if let Some(payload) = preview_v3 {
            check_preview_payload(&mut checks, &payload, v3_id, 3, 40, "v3 preview");
        }
        if let Some(payload) = preview_v2 {
            check_preview_payload(&mut checks, &payload, v2_id, 2, 45, "v3 branch preview v2");
        }
        if let Some(payload) = preview_current {
            check_preview_payload(&mut checks, &payload, v3_id, 3, 40, "v3 branch current preview");
        }
    }
    branch.check_files_intact(&mut checks, "v3-replay");
    checks.assert_empty("R02.6 v3 then replay P");
}
