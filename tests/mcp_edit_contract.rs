//! B03 contract tests for K1/K2/R02/R03 over the real stdio MCP server.
//!
//! Covers protocol parameter validation (`-32602`), structured business
//! errors, the unified `commit` credential envelope, request-id replay and
//! conflict matrices, concurrent/store-lock behaviour, B02 preview binding,
//! explicit preview recovery without new revisions, async jobs and oversized
//! image omission while transport/result limits remain enforced.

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

use cutline::{
    mcp::{McpServer, ToolCall, ToolFuture, ToolHandler, TransportConfig},
    store::Store,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader as AsyncBufReader};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[cfg(unix)]
use std::os::unix::fs::symlink;

fn cutline_binary() -> PathBuf {
    match std::env::var_os("CUTLINE_BIN") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from(env!("CARGO_BIN_EXE_cutline")),
    }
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

fn probe_frames(path: &Path) -> (i64, String) {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-count_frames",
            "-show_entries",
            "stream=nb_read_frames,r_frame_rate",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)
        .output()
        .expect("run ffprobe");
    assert!(output.status.success(), "ffprobe failed: {}", String::from_utf8_lossy(&output.stderr));
    let text = String::from_utf8_lossy(&output.stdout);
    let frames = text
        .lines()
        .find_map(|line| line.strip_prefix("nb_read_frames="))
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .expect("ffprobe frames");
    let rate = text
        .lines()
        .find_map(|line| line.strip_prefix("r_frame_rate="))
        .unwrap_or("")
        .trim()
        .to_string();
    (frames, rate)
}

// ---------------------------------------------------------------------------
// stdio JSON-RPC client
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum Reply {
    Rpc { code: i64, message: String },
    Tool {
        is_error: bool,
        payload: Value,
        content: Vec<Value>,
    },
}

impl Reply {
    fn expect_ok(self, what: &str) -> Value {
        match self {
            Self::Tool { is_error: false, payload, .. } if payload["ok"] == json!(true) => payload,
            Self::Tool { is_error, payload, .. } => {
                panic!("{what}: expected ok tool result, got isError={is_error} payload={payload}")
            }
            Self::Rpc { code, message } => panic!("{what}: unexpected JSON-RPC error {code}: {message}"),
        }
    }

    fn expect_business_error(self, allowed: &[&str], what: &str) -> Value {
        match self {
            Self::Tool { is_error: true, payload, .. } => {
                assert_eq!(payload["ok"], json!(false), "{what}: ok must be false: {payload}");
                let code = payload["error"]["code"].as_str().unwrap_or("");
                assert!(
                    allowed.contains(&code),
                    "{what}: expected structured code in {allowed:?}, got {code:?}: {payload}"
                );
                assert!(
                    payload["error"]["message"].as_str().is_some_and(|m| !m.is_empty()),
                    "{what}: empty error message: {payload}"
                );
                payload
            }
            other => panic!("{what}: expected business error {allowed:?}, got {other:?}"),
        }
    }

    fn expect_rpc_error(self, expected_code: i64, what: &str) {
        match self {
            Self::Rpc { code, message } => {
                assert_eq!(code, expected_code, "{what}: wrong JSON-RPC error code");
                assert!(!message.is_empty(), "{what}: empty JSON-RPC error message");
            }
            other => panic!("{what}: expected JSON-RPC error {expected_code}, got {other:?}"),
        }
    }
}

struct Client {
    label: String,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    stdout_thread: Option<thread::JoinHandle<()>>,
    stderr_thread: Option<thread::JoinHandle<String>>,
    next_id: u64,
    deadline: Instant,
}

struct Finished {
    status: ExitStatus,
    stderr: String,
}

impl Client {
    fn spawn(data: &Path, label: &str) -> Self {
        Self::spawn_with_env(data, label, &[])
    }

    fn spawn_with_env(data: &Path, label: &str, envs: &[(&str, &str)]) -> Self {
        let mut command = Command::new(cutline_binary());
        for (key, value) in envs {
            command.env(key, value);
        }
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
        let mut child = command.spawn().unwrap_or_else(|e| panic!("{label}: spawn failed: {e}"));
        let stdin = child.stdin.take().expect("child stdin");
        let stdout = child.stdout.take().expect("child stdout");
        let stderr = child.stderr.take().expect("child stderr");
        let (tx, lines) = mpsc::channel();
        let stdout_thread = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut buffer = String::new();
            loop {
                buffer.clear();
                match reader.read_line(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = buffer.trim_end_matches(['\n', '\r']).to_string();
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                }
            }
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
            next_id: 1,
            deadline: Instant::now() + Duration::from_secs(180),
        }
    }

    fn initialize(&mut self) {
        let response = self.rpc_call(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "b03-contract", "version": "0"}
            }),
        );
        assert!(response.get("error").is_none(), "{}: initialize failed: {response}", self.label);
        assert_eq!(response["result"]["serverInfo"]["name"], json!("cutline"));
        self.send_notification("notifications/initialized", json!({}));
    }

    fn send_notification(&mut self, method: &str, params: Value) {
        let value = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.write_value(&value);
    }

    fn write_value(&mut self, value: &Value) {
        let text = serde_json::to_string(value).expect("serialize JSON-RPC");
        let stdin = self.stdin.as_mut().unwrap_or_else(|| panic!("{}: stdin closed", self.label));
        writeln!(stdin, "{text}").and_then(|_| stdin.flush()).expect("write JSON-RPC line");
    }

    fn write_raw(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().unwrap_or_else(|| panic!("{}: stdin closed", self.label));
        writeln!(stdin, "{line}").and_then(|_| stdin.flush()).expect("write raw JSON-RPC line");
    }

    fn recv(&mut self) -> Value {
        assert!(Instant::now() < self.deadline, "{}: total timeout exceeded", self.label);
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(60))
            .unwrap_or_else(|error| panic!("{}: waiting for response failed: {error}", self.label));
        let value: Value = serde_json::from_str(&line).unwrap_or_else(|error| {
            panic!("{}: stdout line is not JSON ({error}): {line:?}", self.label)
        });
        assert_eq!(value["jsonrpc"], json!("2.0"), "{}: bad protocol envelope: {value}", self.label);
        value
    }

    fn send_request(&mut self, id: u64, method: &str, params: Value) {
        let value = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.write_value(&value);
    }

    fn allocate_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn rpc_call(&mut self, method: &str, params: Value) -> Value {
        let id = self.allocate_id();
        self.send_request(id, method, params);
        let value = self.recv();
        assert_eq!(value["id"], json!(id), "{}: response id mismatch: {value}", self.label);
        value
    }

    fn tool_call(&mut self, name: &str, arguments: Value) -> Reply {
        let response = self.rpc_call("tools/call", json!({"name": name, "arguments": arguments}));
        if let Some(error) = response.get("error") {
            return Reply::Rpc {
                code: error["code"].as_i64().unwrap_or(0),
                message: error["message"].as_str().unwrap_or("").to_string(),
            };
        }
        let result = &response["result"];
        let is_error = result["isError"].as_bool().expect("tools/call isError");
        let content = result["content"].as_array().expect("tools/call content").clone();
        let text = content
            .first()
            .and_then(|block| block["text"].as_str())
            .unwrap_or_else(|| panic!("{}: missing text content: {response}", self.label));
        let payload: Value = serde_json::from_str(text)
            .unwrap_or_else(|error| panic!("{}: tool text is not JSON ({error}): {text}", self.label));
        Reply::Tool { is_error, payload, content }
    }

    fn project_task(
        &mut self,
        folder: &str,
        action: &str,
        input: Option<Value>,
        job: bool,
    ) -> Reply {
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
        drop(self.stdin.take());
        let status = self
            .child
            .take()
            .expect("child")
            .wait()
            .expect("wait server child");
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        let stderr = self
            .stderr_thread
            .take()
            .map(|handle| handle.join().expect("stderr thread"))
            .unwrap_or_default();
        Finished { status, stderr }
    }
}

impl Drop for Client {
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

fn assert_clean(finished: Finished) {
    assert!(finished.status.success(), "server exited with {:?}", finished.status);
    assert!(finished.stderr.is_empty(), "default stderr must stay quiet: {:?}", finished.stderr);
}

fn tool_ok(reply: Reply, what: &str) -> (Value, Vec<Value>) {
    match reply {
        Reply::Tool { is_error: false, payload, content } if payload["ok"] == json!(true) => {
            (payload, content)
        }
        other => panic!("{what}: expected ok tool result, got {other:?}"),
    }
}

fn tool_business_error(reply: Reply, allowed: &[&str], what: &str) -> (Value, Vec<Value>) {
    match reply {
        Reply::Tool { is_error: true, payload, content } => {
            assert_eq!(payload["ok"], json!(false), "{what}: ok must be false: {payload}");
            let code = payload["error"]["code"].as_str().unwrap_or("");
            assert!(
                allowed.contains(&code),
                "{what}: expected structured code in {allowed:?}, got {code:?}: {payload}"
            );
            assert!(
                payload["error"]["message"].as_str().is_some_and(|message| !message.is_empty()),
                "{what}: empty error message: {payload}"
            );
            (payload, content)
        }
        other => panic!("{what}: expected business error {allowed:?}, got {other:?}"),
    }
}

#[cfg(unix)]
fn relative_path(from_dir: &Path, target: &Path) -> PathBuf {
    use std::path::Component;
    let from: Vec<Component<'_>> = from_dir.components().collect();
    let to: Vec<Component<'_>> = target.components().collect();
    let common = from
        .iter()
        .zip(to.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let mut relative = PathBuf::new();
    for _ in common..from.len() {
        relative.push("..");
    }
    for component in &to[common..] {
        relative.push(component.as_os_str());
    }
    relative
}

#[cfg(unix)]
fn remove_path_entry(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_dir() {
        fs::remove_dir_all(path).expect("remove directory leaf");
    } else {
        fs::remove_file(path).expect("remove file/symlink/fifo leaf");
    }
}

#[cfg(unix)]
fn ffmpeg_program() -> String {
    let output = Command::new("sh")
        .args(["-c", "command -v ffmpeg"])
        .output()
        .expect("locate ffmpeg");
    assert!(output.status.success(), "ffmpeg not found on PATH");
    String::from_utf8(output.stdout).expect("utf8 ffmpeg path").trim().to_string()
}

#[cfg(unix)]
fn staged_preview_entries(revision_id: Uuid) -> Vec<PathBuf> {
    let prefix = format!("cutline-preview-stage-{revision_id}-");
    let Ok(entries) = fs::read_dir(std::env::temp_dir()) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(&prefix)
        })
        .map(|entry| entry.path())
        .collect()
}

#[cfg(unix)]
fn make_red_video(path: &Path) {
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=320x180:r=25:d=2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(path)
        .status()
        .expect("run ffmpeg red target");
    assert!(status.success(), "ffmpeg failed to create external red target");
}

// ---------------------------------------------------------------------------
// Fixture and manifest helpers
// ---------------------------------------------------------------------------

struct Branch {
    _temp: tempfile::TempDir,
    source: PathBuf,
    media: PathBuf,
    data: PathBuf,
}

impl Branch {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let source = temp.path().join("source.mp4");
        make_source_video(&source);
        let (frames, rate) = probe_frames(&source);
        assert_eq!(frames, 50);
        assert_eq!(rate, "25/1");
        let media = temp.path().join("media");
        fs::create_dir_all(&media).expect("media dir");
        let data = temp.path().join("data");
        Self { _temp: temp, source, media, data }
    }

    fn folder(&self) -> String {
        self.media
            .canonicalize()
            .expect("canonical media")
            .to_str()
            .expect("utf8 media path")
            .to_string()
    }

    fn copy_clip(&self) {
        fs::copy(&self.source, self.media.join("clip.mp4")).expect("copy clip");
    }
}

struct Opened {
    project_id: Uuid,
    asset_id: Option<Uuid>,
    folder: String,
}

fn open_project(client: &mut Client, branch: &Branch) -> Opened {
    let folder = branch.folder();
    let opened = client
        .project_task(&folder, "open", None, false)
        .expect_ok("open empty workspace");
    let project_id = Uuid::parse_str(opened["project"]["id"].as_str().expect("project id"))
        .expect("project uuid");
    assert_eq!(opened["project"]["version_count"], json!(0));
    assert!(opened["project"]["current_revision"].is_null());
    Opened { project_id, asset_id: None, folder }
}

fn import_clip(client: &mut Client, branch: &Branch, opened: &mut Opened) -> Uuid {
    branch.copy_clip();
    let imported = client
        .project_task(
            &opened.folder,
            "import",
            Some(json!({"kind": "video", "path": "clip.mp4"})),
            false,
        )
        .expect_ok("import clip");
    assert_eq!(imported["result"]["alias"], json!("a1"));
    assert_eq!(imported["result"]["asset"]["frames"], json!(50));
    let asset_id = Uuid::parse_str(imported["result"]["asset_id"].as_str().expect("asset id"))
        .expect("asset uuid");
    opened.asset_id = Some(asset_id);
    asset_id
}

fn setup_v1(
    client: &mut Client,
    branch: &Branch,
    compact: bool,
    proof: &str,
) -> (Opened, Uuid) {
    let mut opened = open_project(client, branch);
    import_clip(client, branch, &mut opened);
    let reply = client
        .project_task(
            &opened.folder,
            "apply_edit",
            Some(json!({
                "expected_revision": null,
                "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 50}],
                "proof": proof,
                "compact": compact
            })),
            false,
        )
        .expect_ok("create v1 with explicit null");
    let v1_id = Uuid::parse_str(
        reply["project"]["current_revision"]["id"]
            .as_str()
            .expect("v1 id"),
    )
    .expect("v1 uuid");
    assert_eq!(reply["project"]["current_revision"]["number"], json!(1));
    assert_eq!(reply["commit"]["committed"], json!(true));
    assert_eq!(reply["commit"]["revision_id"], json!(v1_id.to_string()));
    assert_eq!(reply["commit"]["revision_number"], json!(1));
    assert_eq!(reply["commit"]["replayed"], json!(false));
    assert_eq!(reply["commit"]["preview_state"], json!("playable"));
    (opened, v1_id)
}

fn delete_input(project_id: Option<Uuid>, parent: Value, request_id: Option<&str>, end: i64) -> Value {
    let mut input = json!({
        "expected_revision": parent,
        "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": end}],
        "proof": "none",
        "compact": true
    });
    if let Some(project_id) = project_id {
        input["project_id"] = json!(project_id.to_string());
    }
    if let Some(request_id) = request_id {
        input["request_id"] = json!(request_id);
    }
    input
}

fn manifest_path(data: &Path, project_id: Uuid) -> PathBuf {
    data.join("projects")
        .join(project_id.to_string())
        .join("project.json")
}

fn manifest_bytes(data: &Path, project_id: Uuid) -> Vec<u8> {
    fs::read(manifest_path(data, project_id)).expect("read project.json")
}

fn read_manifest(data: &Path, project_id: Uuid) -> Value {
    let bytes = manifest_bytes(data, project_id);
    serde_json::from_slice(&bytes).expect("parse project.json")
}

fn turn_count(manifest: &Value) -> usize {
    manifest["turns"].as_array().map_or(0, Vec::len)
}

fn revision_by_number<'a>(manifest: &'a Value, number: usize) -> &'a Value {
    manifest["revisions"]
        .as_array()
        .expect("revisions")
        .iter()
        .find(|revision| revision["number"].as_u64() == Some(number as u64))
        .unwrap_or_else(|| panic!("missing v{number} in manifest"))
}

fn revision_dir_names(data: &Path, project_id: Uuid) -> BTreeSet<String> {
    let root = data.join("projects").join(project_id.to_string()).join("revisions");
    let Ok(entries) = fs::read_dir(&root) else {
        return BTreeSet::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect()
}

fn check_commit(
    payload: &Value,
    request_id: Option<&str>,
    revision_id: Uuid,
    revision_number: usize,
    replayed: bool,
    preview_state: &str,
) {
    let commit = &payload["commit"];
    assert!(commit.is_object(), "missing commit credential: {payload}");
    if let Some(request_id) = request_id {
        assert_eq!(commit["request_id"], json!(request_id));
    }
    assert_eq!(commit["committed"], json!(true));
    assert_eq!(commit["revision_id"], json!(revision_id.to_string()));
    assert_eq!(commit["revision_number"], json!(revision_number));
    assert_eq!(commit["replayed"], json!(replayed));
    assert_eq!(commit["preview_state"], json!(preview_state));
}

fn poll_project_job(client: &mut Client, folder: &str, job_id: &str) -> Value {
    for _ in 0..400 {
        let status = client
            .project_task(
                folder,
                "job_status",
                Some(json!({"job_id": job_id})),
                false,
            )
            .expect_ok("job_status");
        if matches!(
            status["state"].as_str(),
            Some("completed" | "failed" | "cancelled")
        ) {
            return status;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("job {job_id} did not become terminal");
}

// ---------------------------------------------------------------------------
// Surfaces: tools/list count/description, initialize instructions, CLI help
// ---------------------------------------------------------------------------

#[test]
fn surfaces_update_tools_list_instructions_and_cli_help_without_changing_tool_count() {
    let branch = Branch::new();
    let mut client = Client::spawn(&branch.data, "surfaces");
    let init = client.rpc_call(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "b03-surfaces", "version": "0"}
        }),
    );
    let instructions = init["result"]["instructions"].as_str().expect("instructions");
    for needle in ["apply_edit", "expected_revision", "request_id", "commit", "preview"] {
        assert!(instructions.contains(needle), "server instructions missing {needle}");
    }
    client.send_notification("notifications/initialized", json!({}));
    let list = client.rpc_call("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().expect("tools");
    let names: Vec<&str> = tools.iter().map(|tool| tool["name"].as_str().unwrap()).collect();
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
        ]
    );
    let project_task = tools
        .iter()
        .find(|tool| tool["name"] == json!("project_task"))
        .expect("project_task definition");
    let description = project_task["description"].as_str().expect("description");
    for needle in ["expected_revision", "request_id", "project_id", "commit", "preview"] {
        assert!(description.contains(needle), "project_task description missing {needle}");
    }
    let action_description = project_task["inputSchema"]["properties"]["action"]["description"]
        .as_str()
        .expect("action description");
    for needle in ["expected_revision", "project_id", "request_id", "retry"] {
        assert!(action_description.contains(needle), "action description missing {needle}");
    }
    assert_clean(client.finish());

    let help = Command::new(cutline_binary())
        .args(["mcp", "--help"])
        .output()
        .expect("run cutline mcp --help");
    assert!(help.status.success());
    let stdout = String::from_utf8(help.stdout).expect("utf8 help");
    assert!(help.stderr.is_empty());
    for needle in [
        "expected_revision",
        "project_id",
        "request_id",
        "commit",
        "retry=true",
        "current/latest",
    ] {
        assert!(stdout.contains(needle), "mcp help missing {needle}");
    }
}

// ---------------------------------------------------------------------------
// K1: protocol parameter validation
// ---------------------------------------------------------------------------

#[test]
fn k1_protocol_parameters_reject_missing_floating_invalid_and_mixed_protocol_without_writes() {
    let branch = Branch::new();
    let mut client = Client::spawn(&branch.data, "k1-params");
    client.initialize();
    let opened = open_project(&mut client, &branch);
    let manifest_before = manifest_bytes(&branch.data, opened.project_id);
    let pid = opened.project_id;
    let folder = opened.folder.clone();

    let valid_ops = json!([{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 50}]);
    let base = |parent: Value| {
        json!({
            "expected_revision": parent,
            "operations": valid_ops,
            "proof": "none",
            "compact": true,
            "project_id": pid.to_string(),
            "request_id": "proto-001"
        })
    };

    let mut cases: Vec<(&str, Value)> = Vec::new();
    // Missing expected_revision.
    let mut missing = base(json!(null));
    missing.as_object_mut().unwrap().remove("expected_revision");
    cases.push(("missing expected_revision", missing));
    // Floating/pseudo-null aliases, including whitespace/case variants.
    for alias in [
        "current", "latest", " Current ", "LATEST", "  latest  ", "", "   ", "null", "NULL",
        " None ", "empty",
    ] {
        cases.push(("floating/pseudo parent", base(json!(alias))));
    }
    // Wrong JSON types for expected_revision.
    for value in [json!(1), json!(true), json!(["v1"]), json!({"version": "v1"})] {
        cases.push(("non-string expected_revision", base(value)));
    }
    // Invalid request_id shapes.
    for rid in [
        json!(""), json!("   "), json!(" lead"), json!("trail "), json!("has\tcontrol"),
        json!("has\ncontrol"), json!("x".repeat(257)), json!(123), json!(null),
    ] {
        let mut input = base(json!(null));
        input["request_id"] = rid;
        cases.push(("invalid request_id", input));
    }
    // request_id without project_id.
    let mut no_project = base(json!(null));
    no_project.as_object_mut().unwrap().remove("project_id");
    cases.push(("request_id without project_id", no_project));
    // Malformed project_id forms.
    for pid_value in [
        json!("not-a-uuid"),
        json!(""),
        json!(42),
        json!(null),
        json!(["00000000-0000-0000-0000-000000000000"]),
    ] {
        let mut input = base(json!(null));
        input["project_id"] = pid_value;
        cases.push(("malformed project_id", input));
    }
    // Unknown fields / mixed speech protocol fields.
    let mut mixed = base(json!(null));
    mixed["schema"] = json!("cutline.speech.v1");
    mixed["edits"] = json!([]);
    mixed["index_snapshot"] = json!("idx-1");
    cases.push(("mixed speech protocol", mixed));
    // Unknown payload fields are parameter errors too.
    let mut unknown_op = base(json!(null));
    unknown_op["operation_type"] = json!("apply_edit");
    cases.push(("unknown payload key", unknown_op));
    for (label, payload) in [
        ("operations not array", json!("bad")),
        ("compact not bool", json!("yes")),
        ("proof invalid enum", json!("bogus")),
        ("operation unknown field", json!([{"op": "append", "shell": "id"}])),
    ] {
        let mut input = base(json!(null));
        if label.starts_with("operation") {
            input["operations"] = payload;
        } else {
            let key = label.split(' ').next().unwrap();
            input[key] = payload;
        }
        cases.push((label, input));
    }

    for (index, (label, input)) in cases.into_iter().enumerate() {
        let reply = client.project_task(&folder, "apply_edit", Some(input), false);
        reply.expect_rpc_error(-32602, &format!("{label} (case {index})"));
    }

    // Job=true on an old floating current request must also be rejected before
    // any job/turn/version is created.
    let current_job = client.project_task(
        &folder,
        "apply_edit",
        Some(delete_input(None, json!("current"), None, 15)),
        true,
    );
    current_job.expect_rpc_error(-32602, "job=true old current request");
    let job_missing = client.project_task(
        &folder,
        "apply_edit",
        Some(delete_input(None, json!("latest"), None, 15)),
        true,
    );
    job_missing.expect_rpc_error(-32602, "job=true latest request");

    assert_eq!(
        manifest_bytes(&branch.data, pid),
        manifest_before,
        "protocol parameter rejections must not modify project.json"
    );
    assert_eq!(
        read_manifest(&branch.data, pid)["revisions"].as_array().map_or(0, Vec::len),
        0
    );
    assert!(!branch.data.join("projects").join(pid.to_string()).join("commits.json").exists());
    assert!(revision_dir_names(&branch.data, pid).is_empty());
    assert_clean(client.finish());
}

// ---------------------------------------------------------------------------
// K1/R02: business errors, envelope, proof image, compact replay
// ---------------------------------------------------------------------------

#[test]
fn k1_business_errors_and_commit_envelope_preserve_project_result_summary_and_images() {
    let branch = Branch::new();
    let mut client = Client::spawn(&branch.data, "k1-business");
    client.initialize();
    let (opened, v1_id) = setup_v1(&mut client, &branch, true, "none");
    let pid = opened.project_id;
    let folder = opened.folder.clone();
    let manifest_v1 = manifest_bytes(&branch.data, pid);
    let turns_v1 = turn_count(&read_manifest(&branch.data, pid));

    // Explicit null on an occupied timeline is valid JSON shape but a business
    // parent conflict, not a protocol error.
    client
        .project_task(
            &folder,
            "apply_edit",
            Some(delete_input(None, Value::Null, None, 15)),
            false,
        )
        .expect_business_error(&["parent_conflict"], "explicit null on occupied timeline");
    // Wrong project id.
    let wrong_pid = Uuid::new_v4();
    let wrong_project = client.project_task(
        &folder,
        "apply_edit",
        Some(delete_input(Some(wrong_pid), json!("v1"), Some("wrong-proj"), 15)),
        false,
    );
    let error = wrong_project.expect_business_error(&["project_mismatch"], "wrong project_id");
    assert_eq!(error["error"]["code"], json!("project_mismatch"));
    // Unknown revision alias.
    let missing_rev = client.project_task(
        &folder,
        "apply_edit",
        Some(delete_input(Some(pid), json!("v99"), Some("missing-rev"), 15)),
        false,
    );
    missing_rev.expect_business_error(&["revision_not_found"], "revision_not_found");
    // Out-of-range planning failure is a structured business error.
    let bad_plan = client.project_task(
        &folder,
        "apply_edit",
        Some(json!({
            "project_id": pid.to_string(),
            "request_id": "bad-plan",
            "expected_revision": "v1",
            "operations": [{"op": "remove_range", "start_frame": 100, "end_frame": 120}],
            "proof": "none",
            "compact": true
        })),
        false,
    );
    bad_plan.expect_business_error(&["invalid_edit"], "planning error invalid_edit");
    assert_eq!(manifest_bytes(&branch.data, pid), manifest_v1, "rejected edits must not write");

    // First request-bearing edit with proof image (compact=false, proof=changed).
    let request_id = "contract-cut-p";
    let input = json!({
        "project_id": pid.to_string(),
        "request_id": request_id,
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
        "proof": "changed",
        "compact": false
    });
    let reply = client.project_task(&folder, "apply_edit", Some(input.clone()), false);
    let (payload, content, is_error) = match reply {
        Reply::Tool { is_error, payload, content } => (payload, content, is_error),
        other => panic!("unexpected reply: {other:?}"),
    };
    assert!(!is_error, "first request edit failed: {payload}");
    assert_eq!(payload["ok"], json!(true));
    assert_eq!(payload["action"], json!("apply_edit"));
    assert_eq!(payload["command"], json!("project.task"));
    assert!(payload["summary"].as_str().is_some_and(|text| !text.is_empty()));
    assert_eq!(payload["project"]["version_count"], json!(2));
    assert_eq!(payload["project"]["current_revision"]["number"], json!(2));
    let v2_id = Uuid::parse_str(
        payload["project"]["current_revision"]["id"]
            .as_str()
            .expect("v2 id"),
    )
    .expect("v2 uuid");
    check_commit(&payload, Some(request_id), v2_id, 2, false, "playable");
    let proof_frames = payload["result"]["proof_frames"]
        .as_array()
        .expect("JSON result proof_frames");
    assert!(!proof_frames.is_empty(), "changed proof should select frames");
    assert!(content.len() >= 2, "proof image block expected: {content:?}");
    assert_eq!(content[1]["type"], json!("image"));
    assert_eq!(content[1]["mimeType"], json!("image/jpeg"));
    assert!(content[1]["data"].as_str().is_some_and(|data| data.len() > 100));

    // Same request_id replayed with a different presentation form (compact +
    // proof none) still returns the original v2 with replayed=true.
    let replay = client.project_task(
        &folder,
        "apply_edit",
        Some(delete_input(Some(pid), json!("v1"), Some(request_id), 15)),
        false,
    );
    let replay_payload = replay.expect_ok("compact replay");
    check_commit(&replay_payload, Some(request_id), v2_id, 2, true, "playable");
    assert_eq!(replay_payload["project"]["current_revision"]["id"], json!(v2_id.to_string()));
    assert_eq!(replay_payload["project"]["version_count"], json!(2));

    // Same id, changed content/parent conflicts with zero writes.
    let manifest_after_v2 = manifest_bytes(&branch.data, pid);
    let changed = client.project_task(
        &folder,
        "apply_edit",
        Some(delete_input(Some(pid), json!("v1"), Some(request_id), 16)),
        false,
    );
    changed.expect_business_error(&["request_conflict"], "same id changed content");
    let changed_parent = client.project_task(
        &folder,
        "apply_edit",
        Some(delete_input(Some(pid), json!(v2_id.to_string()), Some(request_id), 15)),
        false,
    );
    changed_parent.expect_business_error(&["request_conflict"], "same id changed parent");
    // New id against stale parent.
    let stale = client.project_task(
        &folder,
        "apply_edit",
        Some(delete_input(Some(pid), json!("v1"), Some("contract-cut-q"), 15)),
        false,
    );
    stale.expect_business_error(&["parent_conflict"], "new id stale parent");
    // Legacy no-request-id explicit parent branch only gets parent conflict.
    let legacy_stale = client.project_task(
        &folder,
        "apply_edit",
        Some(delete_input(None, json!("v1"), None, 15)),
        false,
    );
    legacy_stale.expect_business_error(&["parent_conflict"], "legacy no-id stale parent");
    assert_eq!(
        manifest_bytes(&branch.data, pid),
        manifest_after_v2,
        "business conflicts must leave project.json byte-identical"
    );
    let manifest = read_manifest(&branch.data, pid);
    assert_eq!(manifest["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(revision_by_number(&manifest, 2)["id"], json!(v2_id.to_string()));
    assert_eq!(revision_by_number(&manifest, 2)["parent"], json!(v1_id.to_string()));
    assert_eq!(turn_count(&manifest), turns_v1);
    assert_eq!(
        revision_dir_names(&branch.data, pid),
        BTreeSet::from([v1_id.to_string(), v2_id.to_string()])
    );
    assert_clean(client.finish());
}

// ---------------------------------------------------------------------------
// R02: replay stays on original commit across restart, v3 and undo; concurrency
// ---------------------------------------------------------------------------

#[test]
fn r02_replay_returns_original_commit_across_restart_v3_and_undo_and_concurrent_ids_commit_once() {
    let branch = Branch::new();
    let mut client = Client::spawn(&branch.data, "r02-replay-1");
    client.initialize();
    let (opened, v1_id) = setup_v1(&mut client, &branch, true, "none");
    let pid = opened.project_id;
    let folder = opened.folder.clone();

    let p_input = delete_input(Some(pid), json!("v1"), Some("replay-p-001"), 15);
    let first = client
        .project_task(&folder, "apply_edit", Some(p_input.clone()), false)
        .expect_ok("P -> v2");
    let v2_id = Uuid::parse_str(first["commit"]["revision_id"].as_str().expect("v2 id")).expect("v2 uuid");
    check_commit(&first, Some("replay-p-001"), v2_id, 2, false, "playable");
    let manifest_v2 = read_manifest(&branch.data, pid);
    let turns_v2 = turn_count(&manifest_v2);
    assert_clean(client.finish());

    // Restart replay with raw reversed key order; same v2 and byte-identical revisions.
    let mut client = Client::spawn(&branch.data, "r02-replay-2");
    client.initialize();
    let raw_replay = format!(
        r#"{{"jsonrpc":"2.0","id":99,"method":"tools/call","params":{{"name":"project_task","arguments":{{"action":"apply_edit","folder":{},"input":{{"request_id":"replay-p-001","project_id":"{}","expected_revision":"v1","compact":true,"proof":"none","operations":[{{"op":"remove_range","start_frame":10,"end_frame":15}}]}}}}}}}}"#,
        serde_json::to_string(&folder).unwrap(),
        pid
    );
    client.write_raw(&raw_replay);
    let raw_response = client.recv();
    assert!(raw_response.get("error").is_none(), "raw replay failed: {raw_response}");
    let raw_payload: Value = serde_json::from_str(
        raw_response["result"]["content"][0]["text"]
            .as_str()
            .expect("raw replay text"),
    )
    .expect("raw replay payload");
    check_commit(&raw_payload, Some("replay-p-001"), v2_id, 2, true, "playable");
    assert_eq!(raw_payload["project"]["current_revision"]["id"], json!(v2_id.to_string()));
    assert_eq!(read_manifest(&branch.data, pid)["revisions"], manifest_v2["revisions"]);
    assert_eq!(turn_count(&read_manifest(&branch.data, pid)), turns_v2);

    // New Q on v2 creates v3 (40 frames); replaying P still returns v2 while
    // project.current_revision remains v3.
    let q_id = "replay-q-002";
    let q = client
        .project_task(
            &folder,
            "apply_edit",
            Some(delete_input(Some(pid), json!(v2_id.to_string()), Some(q_id), 15)),
            false,
        )
        .expect_ok("Q -> v3");
    let v3_id = Uuid::parse_str(q["commit"]["revision_id"].as_str().expect("v3 id")).expect("v3 uuid");
    check_commit(&q, Some(q_id), v3_id, 3, false, "playable");
    let replay_p = client
        .project_task(&folder, "apply_edit", Some(p_input.clone()), false)
        .expect_ok("replay P after v3");
    check_commit(&replay_p, Some("replay-p-001"), v2_id, 2, true, "playable");
    assert_eq!(replay_p["project"]["current_revision"]["id"], json!(v3_id.to_string()));
    assert_eq!(replay_p["project"]["version_count"], json!(3));
    let manifest_v3 = read_manifest(&branch.data, pid);
    assert_eq!(
        manifest_v3["revisions"].as_array().unwrap().len(),
        3,
        "replay must not add a version"
    );
    assert_eq!(revision_by_number(&manifest_v3, 2)["frames"], json!(45));
    assert_eq!(revision_by_number(&manifest_v3, 3)["frames"], json!(40));
    assert_eq!(
        revision_by_number(&manifest_v3, 3)["parent"],
        json!(v2_id.to_string())
    );
    // Concurrency: two different request ids based on the same v3 parent; only
    // one may commit, the other gets a structured conflict/busy error.
    let folder_clone = folder.clone();
    let pid_text = pid.to_string();
    let before_concurrent = manifest_bytes(&branch.data, pid);
    let id_a = client.allocate_id();
    client.send_request(
        id_a,
        "tools/call",
        json!({"name":"project_task","arguments":{"folder":folder_clone,"action":"apply_edit","input":{
            "project_id": pid_text, "request_id":"concurrent-a", "expected_revision": v3_id.to_string(),
            "operations":[{"op":"remove_range","start_frame":5,"end_frame":8}], "proof":"none","compact":true
        }}}),
    );
    let id_b = client.allocate_id();
    client.send_request(
        id_b,
        "tools/call",
        json!({"name":"project_task","arguments":{"folder":folder,"action":"apply_edit","input":{
            "project_id": pid.to_string(), "request_id":"concurrent-b", "expected_revision": v3_id.to_string(),
            "operations":[{"op":"remove_range","start_frame":5,"end_frame":8}], "proof":"none","compact":true
        }}}),
    );
    let mut responses = Vec::new();
    responses.push(client.recv());
    responses.push(client.recv());
    let mut successes = 0usize;
    let mut failures = 0usize;
    for response in responses {
        assert!(response.get("error").is_none(), "concurrent call RPC error: {response}");
        let result = &response["result"];
        let payload: Value = serde_json::from_str(
            result["content"][0]["text"].as_str().expect("concurrent text"),
        )
        .expect("concurrent payload");
        if result["isError"] == json!(false) {
            successes += 1;
            assert_eq!(payload["ok"], json!(true));
            check_commit(&payload, None, Uuid::parse_str(payload["commit"]["revision_id"].as_str().unwrap()).unwrap(), 4, false, "playable");
        } else {
            failures += 1;
            let code = payload["error"]["code"].as_str().unwrap_or("");
            assert!(
                matches!(code, "parent_conflict" | "workspace_busy"),
                "unexpected concurrent failure: {payload}"
            );
        }
    }
    assert_eq!(successes, 1, "exactly one concurrent same-parent edit may commit");
    assert_eq!(failures, 1);
    assert!(manifest_bytes(&branch.data, pid) != before_concurrent);
    let manifest_v4 = read_manifest(&branch.data, pid);
    assert_eq!(manifest_v4["revisions"].as_array().unwrap().len(), 4);
    assert_eq!(manifest_v4["current"].as_str().unwrap().parse::<Uuid>().ok(), manifest_v4["revisions"][3]["id"].as_str().and_then(|s| s.parse().ok()));
    let v4_id = Uuid::parse_str(manifest_v4["current"].as_str().unwrap()).unwrap();
    assert_eq!(revision_by_number(&manifest_v4, 4)["frames"], json!(37));
    assert_clean(client.finish());

    // Undo/activate cursor back to v1 while stopped; replaying P returns original
    // v2 with replayed=true but must not pull the current cursor back.
    let project_path = manifest_path(&branch.data, pid);
    let mut project: Value = serde_json::from_slice(&fs::read(&project_path).unwrap()).unwrap();
    project["current"] = json!(v1_id.to_string());
    fs::write(&project_path, serde_json::to_vec_pretty(&project).unwrap()).unwrap();
    let manifest_undone_bytes = fs::read(&project_path).unwrap();

    let mut client = Client::spawn(&branch.data, "r02-undo-3");
    client.initialize();
    let undo_replay = client
        .project_task(&folder, "apply_edit", Some(p_input), false)
        .expect_ok("replay P after undo");
    check_commit(&undo_replay, Some("replay-p-001"), v2_id, 2, true, "playable");
    assert_eq!(undo_replay["project"]["current_revision"]["id"], json!(v1_id.to_string()));
    assert_eq!(undo_replay["project"]["current_revision"]["number"], json!(1));
    assert_eq!(undo_replay["project"]["version_count"], json!(4));
    let after_undo = read_manifest(&branch.data, pid);
    assert_eq!(after_undo["current"], json!(v1_id.to_string()));
    assert_eq!(after_undo["revisions"].as_array().unwrap().len(), 4);
    assert_eq!(fs::read(&project_path).unwrap(), manifest_undone_bytes);
    assert_eq!(turn_count(&after_undo), turns_v2);
    // Historic v2/v3/v4 previews remain readable and still bind their own UUIDs.
    for (version, expected_id, frames) in [
        ("v2", v2_id, 45),
        ("v3", v3_id, 40),
        ("v4", v4_id, 37),
    ] {
        let preview = client
            .project_task(&folder, "preview", Some(json!({"version": version})), false)
            .expect_ok("historic preview");
        assert_eq!(preview["result"]["version"]["id"], json!(expected_id.to_string()));
        assert_eq!(preview["result"]["frames"], json!(frames));
        assert_eq!(preview["result"]["preview_status"]["state"], json!("playable"));
    }
    assert_clean(client.finish());
}

// ---------------------------------------------------------------------------
// R02 lock: external Store lock maps to structured store_locked and writes zero
// ---------------------------------------------------------------------------

#[test]
fn r02_store_lock_is_structured_and_never_writes() {
    let branch = Branch::new();
    let mut client = Client::spawn(&branch.data, "r02-store-lock");
    client.initialize();
    let (opened, v1_id) = setup_v1(&mut client, &branch, true, "none");
    let pid = opened.project_id;
    let folder = opened.folder.clone();
    let before = manifest_bytes(&branch.data, pid);
    let turns = turn_count(&read_manifest(&branch.data, pid));

    // Hold the data-directory Store lock from another handle in this process.
    let held_store = Store::open(&branch.data).expect("hold Store lock");
    let reply = client.project_task(
        &folder,
        "apply_edit",
        Some(delete_input(Some(pid), json!("v1"), Some("locked-req"), 15)),
        false,
    );
    let payload = reply.expect_business_error(&["store_locked"], "store locked request");
    assert_eq!(payload["error"]["code"], json!("store_locked"));
    assert_eq!(manifest_bytes(&branch.data, pid), before);
    assert_eq!(read_manifest(&branch.data, pid)["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(read_manifest(&branch.data, pid)["current"], json!(v1_id.to_string()));
    assert_eq!(turn_count(&read_manifest(&branch.data, pid)), turns);
    drop(held_store);

    // After releasing the lock the same request id was not burned and commits.
    let retry = client
        .project_task(
            &folder,
            "apply_edit",
            Some(delete_input(Some(pid), json!("v1"), Some("locked-req"), 15)),
            false,
        )
        .expect_ok("retry after lock released");
    let v2_id = Uuid::parse_str(retry["commit"]["revision_id"].as_str().unwrap()).unwrap();
    check_commit(&retry, Some("locked-req"), v2_id, 2, false, "playable");
    assert_eq!(read_manifest(&branch.data, pid)["revisions"].as_array().unwrap().len(), 2);
    assert_clean(client.finish());
}

// ---------------------------------------------------------------------------
// K2/R03: preview failure keeps commit; retry recovers only preview; export
// does not trigger worker
// ---------------------------------------------------------------------------

#[test]
fn r03_preview_failure_returns_commit_and_retry_recovers_preview_without_new_version() {
    let branch = Branch::new();
    let mut client = Client::spawn(&branch.data, "r03-preview-1");
    client.initialize();
    let (opened, v1_id) = setup_v1(&mut client, &branch, true, "none");
    let pid = opened.project_id;
    let folder = opened.folder.clone();
    let asset_id = opened.asset_id.expect("asset id");
    assert_clean(client.finish());

    // Remove the project-local imported media while the server is stopped so
    // the next commit still succeeds but preview rendering fails.
    let source_media = branch
        .data
        .join("projects")
        .join(pid.to_string())
        .join("media")
        .join(format!("{asset_id}.mp4"));
    assert!(source_media.is_file(), "imported source media must exist: {}", source_media.display());
    fs::remove_file(&source_media).expect("temporarily remove project source media");

    let mut client = Client::spawn(&branch.data, "r03-preview-2");
    client.initialize();
    let request_id = "preview-fail-req";
    let input = delete_input(Some(pid), json!("v1"), Some(request_id), 15);
    let failure = client.project_task(&folder, "apply_edit", Some(input.clone()), false);
    let payload = failure.expect_business_error(&["preview_failed"], "post-commit preview failure");
    assert_eq!(payload["error"]["code"], json!("preview_failed"));
    assert_eq!(payload["error"]["retryable"], json!(true));
    let v2_id = Uuid::parse_str(
        payload["commit"]["revision_id"]
            .as_str()
            .expect("commit revision id"),
    )
    .expect("v2 uuid");
    check_commit(&payload, Some(request_id), v2_id, 2, false, "failed");
    assert!(
        payload["commit"]["preview_error"]["code"].as_str().is_some_and(|code| !code.is_empty()),
        "failed credential must carry a structured preview error: {payload}"
    );
    assert_eq!(payload["project"]["current_revision"]["id"], json!(v2_id.to_string()));
    assert_eq!(payload["project"]["version_count"], json!(2));
    assert_eq!(payload["action"], json!("apply_edit"));
    assert!(payload["summary"].as_str().is_some_and(|text| !text.is_empty()));
    assert!(payload["result"].is_string() || payload["result"].is_object());

    let manifest_failed = read_manifest(&branch.data, pid);
    assert_eq!(manifest_failed["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(
        manifest_failed["previews"][v2_id.to_string()]["state"],
        json!("failed")
    );
    assert_eq!(revision_by_number(&manifest_failed, 2)["frames"], json!(45));
    let turns = turn_count(&manifest_failed);
    let manifest_failed_bytes = manifest_bytes(&branch.data, pid);

    // Replay of the same request id after restart returns the original failed
    // credential with replayed=true and does not add a version or re-render.
    assert_clean(client.finish());
    let mut client = Client::spawn(&branch.data, "r03-preview-3");
    client.initialize();
    let replay = client.project_task(&folder, "apply_edit", Some(input.clone()), false);
    let replay_payload = replay.expect_business_error(&["preview_failed"], "replay failed preview");
    check_commit(&replay_payload, Some(request_id), v2_id, 2, true, "failed");
    assert_eq!(manifest_bytes(&branch.data, pid), manifest_failed_bytes);

    // Normal preview query stays read-only and reports the failed state/error.
    let preview_failed = client.project_task(&folder, "preview", Some(json!({"version": "v2"})), false);
    let preview_error = preview_failed.expect_business_error(&["preview_failed"], "preview query failed state");
    assert_eq!(preview_error["error"]["details"]["preview_state"], json!("failed"));
    assert_eq!(manifest_bytes(&branch.data, pid), manifest_failed_bytes);

    // Pure project exports do not call the worker or mutate the failed preview.
    let srt = client
        .project_task(
            &folder,
            "export",
            Some(json!({"format": "srt", "version": "v2", "path": "out/v2.srt"})),
            false,
        )
        .expect_ok("export srt while preview failed");
    assert_eq!(srt["result"]["version"]["id"], json!(v2_id.to_string()));
    let fcpxml = client
        .project_task(
            &folder,
            "export",
            Some(json!({"format": "fcpxml", "version": "v2", "path": "out/v2.fcpxml"})),
            false,
        )
        .expect_ok("export fcpxml while preview failed");
    assert_eq!(fcpxml["result"]["version"]["id"], json!(v2_id.to_string()));
    assert_eq!(manifest_bytes(&branch.data, pid), manifest_failed_bytes);
    assert_eq!(read_manifest(&branch.data, pid)["previews"][v2_id.to_string()]["state"], json!("failed"));

    // Restore the media and explicitly retry preview for the same UUID.
    fs::copy(&branch.source, &source_media).expect("restore project source media");
    let retry = client
        .project_task(
            &folder,
            "preview",
            Some(json!({"version": "v2", "project_id": pid.to_string(), "retry": true})),
            false,
        )
        .expect_ok("explicit preview retry");
    assert_eq!(retry["action"], json!("preview"));
    assert_eq!(retry["result"]["version"]["id"], json!(v2_id.to_string()));
    assert_eq!(retry["result"]["version"]["number"], json!(2));
    assert_eq!(retry["result"]["frames"], json!(45));
    assert_eq!(retry["result"]["rate"], json!({"num": 25, "den": 1}));
    assert_eq!(retry["result"]["preview_status"]["state"], json!("playable"));
    let preview_path = PathBuf::from(retry["result"]["video_path"].as_str().expect("video path"));
    assert!(preview_path.is_file(), "retried preview missing");
    assert_eq!(
        retry["result"]["size_bytes"].as_u64(),
        Some(fs::metadata(&preview_path).unwrap().len())
    );
    let (frames, rate) = probe_frames(&preview_path);
    assert_eq!(frames, 45);
    assert_eq!(rate, "25/1");
    let generation_after_retry = retry["result"]["preview_report"]["generation"]
        .as_u64()
        .expect("retry generation");
    assert!(generation_after_retry >= 2, "retry should create a new generation: {retry}");

    let manifest_recovered = read_manifest(&branch.data, pid);
    assert_eq!(manifest_recovered["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(manifest_recovered["current"], json!(v2_id.to_string()));
    assert_eq!(turn_count(&manifest_recovered), turns);
    assert_eq!(manifest_recovered["previews"][v2_id.to_string()]["state"], json!("playable"));
    assert_eq!(revision_by_number(&manifest_recovered, 2)["id"], json!(v2_id.to_string()));

    // Retrying an already playable preview is a read-only no-op: success with
    // an explicit playable decision and no generation/version/manifest change.
    let manifest_recovered_bytes = manifest_bytes(&branch.data, pid);
    let preview_bytes_before_noop = fs::read(&preview_path).unwrap();
    let retry_again = client
        .project_task(
            &folder,
            "preview",
            Some(json!({"version": "v2", "retry": true})),
            false,
        )
        .expect_ok("retry playable preview is a no-op");
    assert_eq!(retry_again["result"]["preview_status"]["state"], json!("playable"));
    assert_eq!(retry_again["result"]["preview_report"]["outcome"], json!("observed"));
    assert_eq!(retry_again["result"]["preview_changed"], json!(false));
    assert_eq!(
        retry_again["result"]["preview_report"]["generation"].as_u64(),
        Some(generation_after_retry)
    );
    assert_eq!(manifest_bytes(&branch.data, pid), manifest_recovered_bytes);
    assert_eq!(fs::read(&preview_path).unwrap(), preview_bytes_before_noop);

    // Replaying the original request after preview recovery now reports the
    // original v2 as replayed with preview_state=playable and no new version.
    let replay_ok = client
        .project_task(&folder, "apply_edit", Some(input), false)
        .expect_ok("replay after preview recovered");
    check_commit(&replay_ok, Some(request_id), v2_id, 2, true, "playable");
    assert_eq!(replay_ok["project"]["version_count"], json!(2));
    assert_eq!(revision_dir_names(&branch.data, pid), BTreeSet::from([v1_id.to_string(), v2_id.to_string()]));
    assert_clean(client.finish());
}

// ---------------------------------------------------------------------------
// R03 restart: abandoned active task and missing preview file recover on retry
// ---------------------------------------------------------------------------

#[test]
fn r03_restart_recovers_ownerless_generating_task_and_missing_preview_without_new_version() {
    let branch = Branch::new();
    let mut client = Client::spawn(&branch.data, "r03-restart-1");
    client.initialize();
    let (opened, v1_id) = setup_v1(&mut client, &branch, true, "none");
    let pid = opened.project_id;
    let folder = opened.folder.clone();
    let turns = turn_count(&read_manifest(&branch.data, pid));
    assert_clean(client.finish());

    // Simulate a process that died while generating v1's preview: active
    // persisted task + generating preview state and no live lease holder.
    let preview_path = branch
        .data
        .join("projects")
        .join(pid.to_string())
        .join("revisions")
        .join(v1_id.to_string())
        .join("preview.mp4");
    assert!(preview_path.is_file());
    fs::remove_file(&preview_path).expect("remove preview to simulate interrupted install");
    let project_path = manifest_path(&branch.data, pid);
    let mut project: Value = serde_json::from_slice(&fs::read(&project_path).unwrap()).unwrap();
    project["previews"][v1_id.to_string()] = json!({"state": "generating"});
    project["preview_tasks"] = json!({
        v1_id.to_string(): {
            "task_id": Uuid::new_v4().to_string(),
            "revision_id": v1_id.to_string(),
            "generation": 1,
            "state": "generating",
            "created_at_ms": 1,
            "started_at_ms": 2
        }
    });
    fs::write(&project_path, serde_json::to_vec_pretty(&project).unwrap()).unwrap();

    let simulated_bytes = manifest_bytes(&branch.data, pid);
    let mut client = Client::spawn(&branch.data, "r03-restart-2");
    client.initialize();
    // A normal preview query is strictly read-only even for an ownerless
    // active task: it reports preview_unavailable/state without rewriting the
    // manifest or starting a worker.
    let query = client.project_task(&folder, "preview", Some(json!({"version": "v1"})), false);
    let error = query.expect_business_error(&["preview_unavailable"], "read-only abandoned preview query");
    assert_eq!(error["error"]["details"]["preview_state"], json!("generating"));
    assert_eq!(error["error"]["details"]["retry"]["action"], json!("preview"));
    assert_eq!(manifest_bytes(&branch.data, pid), simulated_bytes);

    // Simulate a live worker owner by holding the revision lease file from
    // this process: explicit retry must report an active/no-change state and
    // must not steal the active task or mutate the manifest.
    let lease_dir = branch
        .data
        .join("projects")
        .join(pid.to_string())
        .join(".preview-leases");
    fs::create_dir_all(&lease_dir).expect("lease dir");
    let lease_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lease_dir.join(format!("{v1_id}.lock")))
        .expect("lease file");
    lease_file.try_lock().expect("hold live revision lease");
    let active = client
        .project_task(
            &folder,
            "preview",
            Some(json!({"version": "v1", "retry": true})),
            false,
        )
        .expect_ok("retry while live owner holds lease");
    assert_eq!(active["result"]["preview_status"]["state"], json!("generating"));
    assert_eq!(active["result"]["preview_report"]["outcome"], json!("active"));
    assert_eq!(active["result"]["preview_changed"], json!(false));
    assert_eq!(active["result"]["state_before"], json!("generating"));
    assert_eq!(manifest_bytes(&branch.data, pid), simulated_bytes);
    drop(lease_file);

    // Explicit retry uses the B02 generate entry, reclaims the ownerless task
    // with free-lease evidence and recovers the same committed UUID.
    let retry = client
        .project_task(
            &folder,
            "preview",
            Some(json!({"version": "v1", "retry": true})),
            false,
        )
        .expect_ok("retry abandoned generating preview");
    assert_eq!(retry["result"]["version"]["id"], json!(v1_id.to_string()));
    assert_eq!(retry["result"]["preview_status"]["state"], json!("playable"));
    assert_eq!(retry["result"]["preview_changed"], json!(true));
    assert_eq!(retry["result"]["state_before"], json!("generating"));
    let generation = retry["result"]["preview_report"]["generation"]
        .as_u64()
        .expect("generation");
    assert!(generation >= 2);
    let manifest = read_manifest(&branch.data, pid);
    assert_eq!(manifest["previews"][v1_id.to_string()]["state"], json!("playable"));
    assert_eq!(manifest["preview_tasks"][v1_id.to_string()]["state"], json!("playable"));
    assert_eq!(manifest["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(manifest["current"], json!(v1_id.to_string()));
    assert_eq!(turn_count(&manifest), turns);
    let (frames, _) = probe_frames(&preview_path);
    assert_eq!(frames, 50);
    let manifest = read_manifest(&branch.data, pid);
    assert_eq!(manifest["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(manifest["current"], json!(v1_id.to_string()));
    assert_eq!(turn_count(&manifest), turns);
    assert_eq!(manifest["previews"][v1_id.to_string()]["state"], json!("playable"));

    // A playable record whose file disappeared is reported as preview_missing
    // and retried on the same UUID without creating a new revision.
    fs::remove_file(&preview_path).expect("remove completed preview file");
    let missing_bytes = manifest_bytes(&branch.data, pid);
    let missing = client.project_task(&folder, "preview", Some(json!({"version": "v1"})), false);
    let error = missing.expect_business_error(&["preview_failed"], "missing preview file");
    assert_eq!(
        error["error"]["details"]["preview_error"]["code"],
        json!("preview_missing")
    );
    assert_eq!(manifest_bytes(&branch.data, pid), missing_bytes, "missing-preview query stays read-only");
    let retry_missing = client
        .project_task(
            &folder,
            "preview",
            Some(json!({"version": "v1", "retry": true})),
            false,
        )
        .expect_ok("retry missing preview file");
    assert_eq!(retry_missing["result"]["version"]["id"], json!(v1_id.to_string()));
    assert_eq!(retry_missing["result"]["preview_status"]["state"], json!("playable"));
    assert!(preview_path.is_file());
    let manifest = read_manifest(&branch.data, pid);
    assert_eq!(manifest["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(manifest["current"], json!(v1_id.to_string()));
    assert_eq!(turn_count(&manifest), turns);
    assert_clean(client.finish());
}

// ---------------------------------------------------------------------------
// R03 saved/no-record crash: replay -> query -> explicit retry -> replay image
// ---------------------------------------------------------------------------

#[test]
fn r03_saved_and_legacy_preview_crash_replays_omit_image_then_retry_recovers_same_uuid() {
    let branch = Branch::new();
    let mut client = Client::spawn(&branch.data, "saved-crash-1");
    client.initialize();
    let mut opened = open_project(&mut client, &branch);
    let pid = opened.project_id;
    let folder = opened.folder.clone();
    import_clip(&mut client, &branch, &mut opened);
    let request_id = "saved-crash-001";
    let input = json!({
        "project_id": pid.to_string(),
        "request_id": request_id,
        "expected_revision": null,
        "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 50}],
        "proof": "changed",
        "compact": false
    });
    let (created, created_content) = tool_ok(
        client.project_task(&folder, "apply_edit", Some(input.clone()), false),
        "create v1 with proof image",
    );
    let v1_id = Uuid::parse_str(created["commit"]["revision_id"].as_str().expect("v1 id")).expect("v1 uuid");
    check_commit(&created, Some(request_id), v1_id, 1, false, "playable");
    let proof_frames = created["result"]["proof_frames"]
        .as_array()
        .expect("proof frames")
        .clone();
    assert!(!proof_frames.is_empty());
    assert_eq!(created_content.len(), 2);
    assert_eq!(created_content[1]["type"], json!("image"));
    let preview_path = branch
        .data
        .join("projects")
        .join(pid.to_string())
        .join("revisions")
        .join(v1_id.to_string())
        .join("preview.mp4");
    assert!(preview_path.is_file());
    let turns = turn_count(&read_manifest(&branch.data, pid));
    assert_clean(client.finish());

    // Simulate a crash after the T07 commit and before preview generation:
    // saved preview state, no task record and no preview file.
    fs::remove_file(&preview_path).expect("remove preview");
    let project_path = manifest_path(&branch.data, pid);
    let mut project: Value = serde_json::from_slice(&fs::read(&project_path).unwrap()).unwrap();
    project["previews"][v1_id.to_string()] = json!({"state": "saved"});
    project["preview_tasks"] = json!({});
    fs::write(&project_path, serde_json::to_vec_pretty(&project).unwrap()).unwrap();
    let saved_manifest_bytes = manifest_bytes(&branch.data, pid);

    let mut client = Client::spawn(&branch.data, "saved-crash-2");
    client.initialize();
    // Same request id replay returns the original committed v1 as saved (not
    // falsely playable) and explains the omitted proof image with retrieval.
    let (replay_saved, replay_content) = tool_ok(
        client.project_task(&folder, "apply_edit", Some(input.clone()), false),
        "replay saved preview",
    );
    check_commit(&replay_saved, Some(request_id), v1_id, 1, true, "saved");
    assert_eq!(replay_saved["result"]["proof_frames"], Value::Array(proof_frames.clone()));
    assert_eq!(replay_content.len(), 1, "no image should be attached before preview exists");
    assert_eq!(replay_saved["images_omitted"], json!(true));
    assert_eq!(replay_saved["images_omitted_reason"], json!("preview_not_playable"));
    assert_eq!(replay_saved["retrieval"]["action"], json!("preview"));
    assert_eq!(replay_saved["retrieval"]["input"]["version"], json!(v1_id.to_string()));
    assert_eq!(replay_saved["retrieval"]["input"]["retry"], json!(true));
    assert_eq!(replay_saved["project"]["version_count"], json!(1));
    assert_eq!(manifest_bytes(&branch.data, pid), saved_manifest_bytes);

    // Ordinary preview query stays read-only and reports saved/unavailable.
    let query = client.project_task(&folder, "preview", Some(json!({"version": "v1"})), false);
    let query_error = query.expect_business_error(&["preview_unavailable"], "query saved preview");
    assert_eq!(query_error["error"]["details"]["preview_state"], json!("saved"));
    assert_eq!(query_error["error"]["details"]["retry"]["action"], json!("preview"));
    assert_eq!(manifest_bytes(&branch.data, pid), saved_manifest_bytes);

    // Explicit retry on Saved uses B02 worker generate on the same UUID.
    let retry = client
        .project_task(
            &folder,
            "preview",
            Some(json!({"version": v1_id.to_string(), "project_id": pid.to_string(), "retry": true})),
            false,
        )
        .expect_ok("retry saved preview");
    assert_eq!(retry["result"]["version"]["id"], json!(v1_id.to_string()));
    assert_eq!(retry["result"]["preview_status"]["state"], json!("playable"));
    assert_eq!(retry["result"]["preview_changed"], json!(true));
    assert_eq!(retry["result"]["state_before"], json!("saved"));
    assert_eq!(retry["result"]["preview_report"]["outcome"], json!("generated"));
    assert_eq!(retry["result"]["frames"], json!(50));
    assert!(preview_path.is_file());
    let (frames, rate) = probe_frames(&preview_path);
    assert_eq!(frames, 50);
    assert_eq!(rate, "25/1");
    let manifest_recovered = read_manifest(&branch.data, pid);
    assert_eq!(manifest_recovered["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(manifest_recovered["current"], json!(v1_id.to_string()));
    assert_eq!(manifest_recovered["previews"][v1_id.to_string()]["state"], json!("playable"));
    assert_eq!(turn_count(&manifest_recovered), turns);
    let recovered_manifest_bytes = manifest_bytes(&branch.data, pid);
    let recovered_preview_bytes = fs::read(&preview_path).unwrap();

    // Once playable, replaying the same committed request attaches the fixed
    // revision proof image read-only without changing versions/preview/manifest.
    let (replay_playable, replay_playable_content) = tool_ok(
        client.project_task(&folder, "apply_edit", Some(input.clone()), false),
        "replay after preview recovered",
    );
    check_commit(&replay_playable, Some(request_id), v1_id, 1, true, "playable");
    assert_eq!(replay_playable["result"]["proof_frames"], Value::Array(proof_frames.clone()));
    assert!(replay_playable.get("images_omitted").is_none());
    assert_eq!(replay_playable_content.len(), 2);
    assert_eq!(replay_playable_content[1]["type"], json!("image"));
    assert_eq!(replay_playable_content[1]["mimeType"], json!("image/jpeg"));
    assert_eq!(manifest_bytes(&branch.data, pid), recovered_manifest_bytes);
    assert_eq!(fs::read(&preview_path).unwrap(), recovered_preview_bytes);
    assert_clean(client.finish());

    // Legacy project with no explicit previews/preview_tasks records derives
    // Saved from the missing file and also recovers via explicit retry.
    fs::remove_file(&preview_path).expect("remove preview for legacy case");
    let mut project: Value = serde_json::from_slice(&fs::read(&project_path).unwrap()).unwrap();
    project["previews"] = json!({});
    project["preview_tasks"] = json!({});
    fs::write(&project_path, serde_json::to_vec_pretty(&project).unwrap()).unwrap();
    let legacy_manifest_bytes = manifest_bytes(&branch.data, pid);
    let mut client = Client::spawn(&branch.data, "saved-crash-3");
    client.initialize();
    let (legacy_replay, _) = tool_ok(
        client.project_task(&folder, "apply_edit", Some(input), false),
        "replay legacy saved preview",
    );
    check_commit(&legacy_replay, Some(request_id), v1_id, 1, true, "saved");
    assert_eq!(legacy_replay["images_omitted"], json!(true));
    assert_eq!(legacy_replay["images_omitted_reason"], json!("preview_not_playable"));
    assert_eq!(legacy_replay["retrieval"]["action"], json!("preview"));
    assert_eq!(legacy_replay["retrieval"]["input"]["retry"], json!(true));
    assert_eq!(manifest_bytes(&branch.data, pid), legacy_manifest_bytes);
    let query = client.project_task(&folder, "preview", Some(json!({"version": "v1"})), false);
    let query_error = query.expect_business_error(&["preview_unavailable"], "query legacy saved preview");
    assert_eq!(query_error["error"]["details"]["preview_state"], json!("saved"));
    assert_eq!(manifest_bytes(&branch.data, pid), legacy_manifest_bytes);
    let retry_legacy = client
        .project_task(
            &folder,
            "preview",
            Some(json!({"version": v1_id.to_string(), "retry": true})),
            false,
        )
        .expect_ok("retry legacy saved preview");
    assert_eq!(retry_legacy["result"]["version"]["id"], json!(v1_id.to_string()));
    assert_eq!(retry_legacy["result"]["preview_status"]["state"], json!("playable"));
    assert_eq!(retry_legacy["result"]["preview_changed"], json!(true));
    assert!(preview_path.is_file());
    let manifest = read_manifest(&branch.data, pid);
    assert_eq!(manifest["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(manifest["current"], json!(v1_id.to_string()));
    assert_eq!(turn_count(&manifest), turns);
    assert_clean(client.finish());
}

// ---------------------------------------------------------------------------
// R02 replay proof image: fixed revision image or explicit omission+retrieval
// ---------------------------------------------------------------------------

#[test]
fn r02_replay_proof_changed_returns_fixed_revision_image_or_explicit_omission() {
    let branch = Branch::new();
    let mut client = Client::spawn(&branch.data, "replay-proof-1");
    client.initialize();
    let (opened, _v1_id) = setup_v1(&mut client, &branch, true, "none");
    let pid = opened.project_id;
    let folder = opened.folder.clone();
    let request_id = "proof-replay-001";
    let input = json!({
        "project_id": pid.to_string(),
        "request_id": request_id,
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
        "proof": "changed",
        "compact": false
    });
    let (first, first_content) = tool_ok(
        client.project_task(&folder, "apply_edit", Some(input.clone()), false),
        "first proof=changed edit",
    );
    let v2_id = Uuid::parse_str(first["commit"]["revision_id"].as_str().expect("v2 id")).expect("v2 uuid");
    check_commit(&first, Some(request_id), v2_id, 2, false, "playable");
    let proof_frames = first["result"]["proof_frames"].as_array().expect("proof frames").clone();
    assert!(!proof_frames.is_empty());
    assert_eq!(first_content.len(), 2);
    assert_eq!(first_content[1]["type"], json!("image"));
    let manifest_v2_bytes = manifest_bytes(&branch.data, pid);
    let manifest_v2 = read_manifest(&branch.data, pid);
    let preview_v2 = branch
        .data
        .join("projects")
        .join(pid.to_string())
        .join("revisions")
        .join(v2_id.to_string())
        .join("preview.mp4");
    let preview_v2_bytes = fs::read(&preview_v2).unwrap();

    // Same request id replayed identically must still return the image block
    // (review counterexample 1) while leaving manifest/preview/tasks untouched.
    let (replay, replay_content) = tool_ok(
        client.project_task(&folder, "apply_edit", Some(input.clone()), false),
        "replay proof=changed",
    );
    check_commit(&replay, Some(request_id), v2_id, 2, true, "playable");
    assert_eq!(replay["result"]["proof_frames"], Value::Array(proof_frames.clone()));
    assert!(replay.get("images_omitted").is_none());
    assert_eq!(replay_content.len(), 2);
    assert_eq!(replay_content[1]["type"], json!("image"));
    assert_eq!(replay_content[1]["mimeType"], json!("image/jpeg"));
    assert!(replay_content[1]["data"].as_str().is_some_and(|data| data.len() > 100));
    assert_eq!(manifest_bytes(&branch.data, pid), manifest_v2_bytes);
    assert_eq!(fs::read(&preview_v2).unwrap(), preview_v2_bytes);
    let manifest_after_replay = read_manifest(&branch.data, pid);
    assert_eq!(manifest_after_replay["preview_tasks"], manifest_v2["preview_tasks"]);
    assert_eq!(turn_count(&manifest_after_replay), turn_count(&manifest_v2));

    // Compact presentation replay still carries an image block and compact result.
    let mut compact_input = input.clone();
    compact_input["compact"] = json!(true);
    let (compact_replay, compact_content) = tool_ok(
        client.project_task(&folder, "apply_edit", Some(compact_input), false),
        "compact replay proof=changed",
    );
    check_commit(&compact_replay, Some(request_id), v2_id, 2, true, "playable");
    assert!(compact_replay["result"].as_str().is_some_and(|text| text.contains("Proof frames:")));
    assert!(compact_replay.get("images_omitted").is_none());
    assert_eq!(compact_content.len(), 2);
    assert_eq!(compact_content[1]["type"], json!("image"));
    assert_eq!(manifest_bytes(&branch.data, pid), manifest_v2_bytes);

    // Move current to v3, then replay P with proof=changed: the image/frames
    // must come from the fixed original v2, never from the current v3 cursor.
    let q = client
        .project_task(
            &folder,
            "apply_edit",
            Some(delete_input(Some(pid), json!(v2_id.to_string()), Some("proof-replay-q"), 15)),
            false,
        )
        .expect_ok("Q -> v3");
    let v3_id = Uuid::parse_str(q["commit"]["revision_id"].as_str().expect("v3 id")).expect("v3 uuid");
    check_commit(&q, Some("proof-replay-q"), v3_id, 3, false, "playable");
    let manifest_v3_bytes = manifest_bytes(&branch.data, pid);
    let (replay_v3, replay_v3_content) = tool_ok(
        client.project_task(&folder, "apply_edit", Some(input), false),
        "replay P while current v3",
    );
    check_commit(&replay_v3, Some(request_id), v2_id, 2, true, "playable");
    assert_eq!(replay_v3["project"]["current_revision"]["id"], json!(v3_id.to_string()));
    assert_eq!(replay_v3["result"]["proof_frames"], Value::Array(proof_frames));
    assert_eq!(replay_v3_content.len(), 2);
    assert_eq!(replay_v3_content[1]["type"], json!("image"));
    assert_eq!(manifest_bytes(&branch.data, pid), manifest_v3_bytes);
    assert_eq!(fs::read(&preview_v2).unwrap(), preview_v2_bytes);
    assert_eq!(read_manifest(&branch.data, pid)["revisions"].as_array().unwrap().len(), 3);
    assert_clean(client.finish());
}

// ---------------------------------------------------------------------------
// R03 untrusted preview leaf: symlink/dir/special/outside paths never read
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn r03_untrusted_preview_paths_are_rejected_without_reading_targets_in_query_retry_replay_and_job() {
    let branch = Branch::new();
    let mut client = Client::spawn(&branch.data, "symlink-1");
    client.initialize();
    let (opened, v1_id) = setup_v1(&mut client, &branch, true, "none");
    let pid = opened.project_id;
    let folder = opened.folder.clone();
    let request_id = "symlink-proof-replay";
    let input = json!({
        "project_id": pid.to_string(),
        "request_id": request_id,
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
        "proof": "changed",
        "compact": false
    });
    let (first, first_content) = tool_ok(
        client.project_task(&folder, "apply_edit", Some(input.clone()), false),
        "seed v2 proof image",
    );
    let v2_id = Uuid::parse_str(first["commit"]["revision_id"].as_str().expect("v2 id")).expect("v2 uuid");
    check_commit(&first, Some(request_id), v2_id, 2, false, "playable");
    assert_eq!(first_content.len(), 2);
    assert_eq!(first_content[1]["type"], json!("image"));
    let turns = turn_count(&read_manifest(&branch.data, pid));
    assert_clean(client.finish());

    // External red video outside project/data (and outside the workspace media).
    let external_target = branch._temp.path().join("external-red.mp4");
    make_red_video(&external_target);
    let external_path_text = external_target.to_string_lossy().to_string();
    let preview_path = branch
        .data
        .join("projects")
        .join(pid.to_string())
        .join("revisions")
        .join(v2_id.to_string())
        .join("preview.mp4");
    let manifest_before = manifest_bytes(&branch.data, pid);
    let preview_before = fs::read(&preview_path).expect("initial v2 preview file");
    assert!(!preview_before.is_empty());

    #[derive(Clone, Copy)]
    enum LeafKind {
        AbsoluteSymlink,
        RelativeSymlink,
        DanglingSymlink,
        Directory,
        Fifo,
    }
    for kind in [
        LeafKind::AbsoluteSymlink,
        LeafKind::RelativeSymlink,
        LeafKind::DanglingSymlink,
        LeafKind::Directory,
        LeafKind::Fifo,
    ] {
        let label = match kind {
            LeafKind::AbsoluteSymlink => "absolute external symlink",
            LeafKind::RelativeSymlink => "relative external symlink",
            LeafKind::DanglingSymlink => "dangling symlink",
            LeafKind::Directory => "directory leaf",
            LeafKind::Fifo => "fifo special leaf",
        };
        remove_path_entry(&preview_path);
        match kind {
            LeafKind::AbsoluteSymlink => symlink(&external_target, &preview_path).expect("absolute symlink"),
            LeafKind::RelativeSymlink => {
                let relative = relative_path(preview_path.parent().unwrap(), &external_target);
                symlink(&relative, &preview_path).expect("relative symlink");
            }
            LeafKind::DanglingSymlink => {
                let missing = branch._temp.path().join("missing-target.mp4");
                symlink(&missing, &preview_path).expect("dangling symlink");
            }
            LeafKind::Directory => fs::create_dir(&preview_path).expect("directory leaf"),
            LeafKind::Fifo => {
                let status = Command::new("mkfifo")
                    .arg(&preview_path)
                    .status()
                    .expect("run mkfifo");
                assert!(status.success(), "mkfifo failed");
            }
        }
        assert_eq!(manifest_bytes(&branch.data, pid), manifest_before);

        let mut client = Client::spawn(&branch.data, &format!("symlink-case-{label}"));
        client.initialize();
        let assert_no_target_leak = |value: &Value, content: &[Value]| {
            let text = value.to_string();
            assert!(
                !text.contains(&external_path_text),
                "{label}: response leaked external target path: {text}"
            );
            assert!(
                text.contains("preview_missing") || text.contains("untrusted_preview_path"),
                "{label}: missing preview_missing/untrusted marker: {text}"
            );
            assert_eq!(content.len(), 1, "{label}: unexpected extra content block: {content:?}");
            assert_eq!(content[0]["type"], json!("text"), "{label}: non-text content block: {content:?}");
            assert!(
                content[0]["text"].as_str().is_some_and(|text| !text.contains(&external_path_text)),
                "{label}: content text leaked external target"
            );
        };

        // 1. Normal preview query must fail as untrusted and never follow the leaf.
        let (query_payload, query_content) = tool_business_error(
            client.project_task(&folder, "preview", Some(json!({"version": "v2"})), false),
            &["preview_failed"],
            &format!("{label}: preview query"),
        );
        assert_eq!(query_payload["error"]["code"], json!("preview_failed"));
        assert_eq!(query_payload["error"]["details"]["preview_state"], json!("failed"));
        assert_eq!(
            query_payload["error"]["details"]["preview_error"]["code"],
            json!("preview_missing")
        );
        assert_eq!(
            query_payload["error"]["details"]["reason"],
            json!("untrusted_preview_path")
        );
        // Coordinator-approved B04/B03 redaction revision: preview errors
        // must not expose absolute host/data/project paths in preview_path or
        // anywhere else in the response.
        assert_eq!(
            query_payload["error"]["details"]["preview_path"],
            json!(format!("revisions/{v2_id}/preview.mp4"))
        );
        let query_text = query_payload.to_string();
        assert!(
            !query_text.contains(&branch.data.to_string_lossy().to_string()),
            "preview error leaked absolute data directory: {query_text}"
        );
        assert!(
            !query_text.contains(&preview_path.to_string_lossy().to_string()),
            "preview error leaked absolute preview path: {query_text}"
        );
        assert_no_target_leak(&query_payload, &query_content);
        assert_eq!(manifest_bytes(&branch.data, pid), manifest_before);

        // 2. Explicit retry must reject untrusted leaf without worker writes or target reads.
        let (retry_payload, retry_content) = tool_business_error(
            client.project_task(
                &folder,
                "preview",
                Some(json!({"version": "v2", "retry": true})),
                false,
            ),
            &["preview_failed"],
            &format!("{label}: preview retry"),
        );
        assert_eq!(retry_payload["error"]["code"], json!("preview_failed"));
        assert_eq!(retry_payload["error"]["retryable"], json!(false));
        assert_eq!(
            retry_payload["error"]["details"]["preview_error"]["code"],
            json!("preview_missing")
        );
        assert_eq!(
            retry_payload["error"]["details"]["reason"],
            json!("untrusted_preview_path")
        );
        assert_eq!(
            retry_payload["error"]["details"]["state_before"],
            json!("failed")
        );
        assert_no_target_leak(&retry_payload, &retry_content);
        assert_eq!(manifest_bytes(&branch.data, pid), manifest_before);

        // 3. Timeline view_frames must be rejected before reading the preview leaf.
        let (frames_payload, frames_content) = tool_business_error(
            client.project_task(
                &folder,
                "view_frames",
                Some(json!({"target": "timeline", "id": v2_id.to_string(), "frames": [0]})),
                false,
            ),
            &["preview_failed"],
            &format!("{label}: timeline view_frames"),
        );
        assert_eq!(frames_payload["error"]["code"], json!("preview_failed"));
        assert_eq!(
            frames_payload["error"]["details"]["preview_error"]["code"],
            json!("preview_missing")
        );
        assert_no_target_leak(&frames_payload, &frames_content);
        assert_eq!(manifest_bytes(&branch.data, pid), manifest_before);

        // 3b. Timeline transcription and MP4 export must also reject the
        // untrusted preview leaf before reading/copying it.
        let (transcribe_payload, transcribe_content) = tool_business_error(
            client.project_task(
                &folder,
                "transcribe",
                Some(json!({"target": "timeline", "id": v2_id.to_string(), "compact": true})),
                false,
            ),
            &["preview_failed"],
            &format!("{label}: timeline transcribe"),
        );
        assert_eq!(
            transcribe_payload["error"]["details"]["preview_error"]["code"],
            json!("preview_missing")
        );
        assert_no_target_leak(&transcribe_payload, &transcribe_content);
        assert_eq!(manifest_bytes(&branch.data, pid), manifest_before);

        let export_rel = format!("symlink-out-{}.mp4", Uuid::new_v4());
        let (export_payload, export_content) = tool_business_error(
            client.project_task(
                &folder,
                "export",
                Some(json!({"format": "mp4", "version": v2_id.to_string(), "path": export_rel})),
                false,
            ),
            &["preview_failed"],
            &format!("{label}: mp4 export"),
        );
        assert_eq!(
            export_payload["error"]["details"]["preview_error"]["code"],
            json!("preview_missing")
        );
        assert_no_target_leak(&export_payload, &export_content);
        assert!(!branch.media.join(&export_rel).exists(), "{label}: mp4 export must not copy target");
        assert_eq!(manifest_bytes(&branch.data, pid), manifest_before);

        // 4. proof=changed replay must return preview_failed + commit commit credential
        //    with explicit images_omitted + retrieval and no image from the target.
        let (replay_payload, replay_content) = tool_business_error(
            client.project_task(&folder, "apply_edit", Some(input.clone()), false),
            &["preview_failed"],
            &format!("{label}: replay"),
        );
        check_commit(&replay_payload, Some(request_id), v2_id, 2, true, "failed");
        assert_eq!(replay_payload["ok"], json!(false));
        assert_eq!(replay_payload["images_omitted"], json!(true));
        assert_eq!(
            replay_payload["images_omitted_reason"],
            json!("preview_missing")
        );
        assert_eq!(replay_payload["retrieval"]["action"], json!("preview"));
        assert_eq!(
            replay_payload["retrieval"]["input"]["version"],
            json!(v2_id.to_string())
        );
        assert_eq!(replay_payload["retrieval"]["input"]["retry"], json!(true));
        assert_no_target_leak(&replay_payload, &replay_content);
        assert_eq!(manifest_bytes(&branch.data, pid), manifest_before);

        // 5. job=true path preserves the same structured error/commit/omission
        //    inside a completed result envelope and never emits an image/leak.
        let submitted = client
            .project_task(&folder, "apply_edit", Some(input.clone()), true)
            .expect_ok("submit symlink replay job");
        let job_id = submitted["job_id"].as_str().expect("job id").to_string();
        let status = poll_project_job(&mut client, &folder, &job_id);
        assert_eq!(status["state"], json!("completed"), "{label}: job state: {status}");
        let envelope = &status["result"];
        assert_eq!(envelope["ok"], json!(false));
        assert_eq!(envelope["error"]["code"], json!("preview_failed"));
        check_commit(envelope, Some(request_id), v2_id, 2, true, "failed");
        assert_eq!(envelope["images_omitted"], json!(true));
        assert_eq!(envelope["images_omitted_reason"], json!("preview_missing"));
        assert_eq!(envelope["retrieval"]["action"], json!("preview"));
        assert!(
            !envelope.to_string().contains(&external_path_text),
            "{label}: job result leaked external target path: {envelope}"
        );
        assert!(envelope.get("content").is_none());
        assert!(envelope.get("__cutline_mcp_content").is_none());
        assert_eq!(manifest_bytes(&branch.data, pid), manifest_before);
        assert_eq!(turn_count(&read_manifest(&branch.data, pid)), turns);
        assert_clean(client.finish());
    }

    // After removing the untrusted leaf, the same fixed revision can recover
    // normally via preview retry=true (same UUID, versions unchanged).
    remove_path_entry(&preview_path);
    let mut client = Client::spawn(&branch.data, "symlink-recover");
    client.initialize();
    let recovered = client
        .project_task(
            &folder,
            "preview",
            Some(json!({"version": v2_id.to_string(), "retry": true})),
            false,
        )
        .expect_ok("recover after removing untrusted leaf");
    assert_eq!(recovered["result"]["version"]["id"], json!(v2_id.to_string()));
    assert_eq!(recovered["result"]["preview_status"]["state"], json!("playable"));
    assert_eq!(recovered["result"]["preview_changed"], json!(true));
    let leaf_meta = fs::symlink_metadata(&preview_path).expect("recovered leaf metadata");
    assert!(leaf_meta.file_type().is_file(), "recovered preview must be a regular non-symlink file");
    let (frames, rate) = probe_frames(&preview_path);
    assert_eq!(frames, 45);
    assert_eq!(rate, "25/1");
    let manifest_after = read_manifest(&branch.data, pid);
    assert_eq!(manifest_after["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(manifest_after["current"], json!(v2_id.to_string()));
    assert_eq!(revision_by_number(&manifest_after, 1)["id"], json!(v1_id.to_string()));
    assert_eq!(turn_count(&manifest_after), turns);
    assert_clean(client.finish());
}

// ---------------------------------------------------------------------------
// R03 state authority: persisted non-Playable state rejects stale regular file
// ---------------------------------------------------------------------------

#[test]
fn r03_non_playable_state_with_regular_preview_file_is_rejected_and_recovers_via_retry() {
    let branch = Branch::new();
    let mut client = Client::spawn(&branch.data, "state-gate-1");
    client.initialize();
    let (opened, _v1_id) = setup_v1(&mut client, &branch, true, "none");
    let pid = opened.project_id;
    let folder = opened.folder.clone();
    let request_id = "state-gate-req";
    let input = json!({
        "project_id": pid.to_string(),
        "request_id": request_id,
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
        "proof": "changed",
        "compact": false
    });
    let (created, created_content) = tool_ok(
        client.project_task(&folder, "apply_edit", Some(input.clone()), false),
        "create playable v2",
    );
    let v2_id = Uuid::parse_str(created["commit"]["revision_id"].as_str().expect("v2 id")).expect("v2 uuid");
    check_commit(&created, Some(request_id), v2_id, 2, false, "playable");
    let original_image = created_content[1]["data"].as_str().expect("original proof image").to_string();
    assert!(!original_image.is_empty());
    let preview_path = branch
        .data
        .join("projects")
        .join(pid.to_string())
        .join("revisions")
        .join(v2_id.to_string())
        .join("preview.mp4");
    let original_preview_bytes = fs::read(&preview_path).expect("regular preview bytes");
    let turns = turn_count(&read_manifest(&branch.data, pid));
    assert_clean(client.finish());
    let project_path = manifest_path(&branch.data, pid);

    for state in ["failed", "saved", "pending", "generating"] {
        // Persist a non-Playable state while keeping the old regular preview file.
        let mut project: Value = serde_json::from_slice(&fs::read(&project_path).unwrap()).unwrap();
        project["previews"][v2_id.to_string()] = if state == "failed" {
            json!({"state": "failed", "error": {"code": "render_failed", "message": "simulated failure"}})
        } else {
            json!({"state": state})
        };
        project["preview_tasks"] = json!({});
        fs::write(&project_path, serde_json::to_vec_pretty(&project).unwrap()).unwrap();
        assert!(fs::symlink_metadata(&preview_path).unwrap().file_type().is_file());
        let manifest_before = manifest_bytes(&branch.data, pid);
        let preview_before = fs::read(&preview_path).unwrap();
        let expected_code = if state == "failed" {
            "preview_failed"
        } else {
            "preview_unavailable"
        };
        let expected_preview_error = if state == "failed" {
            "render_failed"
        } else {
            "preview_not_playable"
        };

        let mut client = Client::spawn(&branch.data, &format!("state-gate-{state}"));
        client.initialize();

        // 1. Ordinary preview query must reject the stale regular file.
        let (query_payload, query_content) = tool_business_error(
            client.project_task(&folder, "preview", Some(json!({"version": "v2"})), false),
            &[expected_code],
            &format!("{state}: preview query"),
        );
        assert_eq!(query_payload["error"]["details"]["preview_state"], json!(state));
        assert_eq!(
            query_payload["error"]["details"]["preview_error"]["code"],
            json!(expected_preview_error)
        );
        assert_eq!(
            query_payload["error"]["details"]["reason"],
            json!("preview_state_not_playable")
        );
        assert_eq!(
            query_payload["error"]["details"]["retry"]["action"],
            json!("preview")
        );
        assert_eq!(
            query_payload["error"]["details"]["retry"]["input"]["retry"],
            json!(true)
        );
        assert!(query_payload.get("result").is_none());
        assert_eq!(query_content.len(), 1);
        assert_eq!(query_content[0]["type"], json!("text"));

        // 2. Timeline view_frames must reject before extracting the stale file.
        let (frames_payload, frames_content) = tool_business_error(
            client.project_task(
                &folder,
                "view_frames",
                Some(json!({"target": "timeline", "id": v2_id.to_string(), "frames": [0]})),
                false,
            ),
            &[expected_code],
            &format!("{state}: view_frames"),
        );
        assert_eq!(
            frames_payload["error"]["details"]["preview_error"]["code"],
            json!(expected_preview_error)
        );
        assert_eq!(frames_content.len(), 1);
        assert_eq!(frames_content[0]["type"], json!("text"));

        // 3. Timeline transcribe must fail at the preview gate, not enter ASR.
        let (transcribe_payload, transcribe_content) = tool_business_error(
            client.project_task(
                &folder,
                "transcribe",
                Some(json!({"target": "timeline", "id": v2_id.to_string(), "compact": true})),
                false,
            ),
            &[expected_code],
            &format!("{state}: transcribe"),
        );
        assert_eq!(
            transcribe_payload["error"]["details"]["preview_error"]["code"],
            json!(expected_preview_error)
        );
        assert_eq!(transcribe_content.len(), 1);

        // 4. MP4 export must reject without writing the output file.
        let export_rel = format!("state-gate-{state}.mp4");
        let (export_payload, export_content) = tool_business_error(
            client.project_task(
                &folder,
                "export",
                Some(json!({"format": "mp4", "version": v2_id.to_string(), "path": export_rel})),
                false,
            ),
            &[expected_code],
            &format!("{state}: export mp4"),
        );
        assert_eq!(
            export_payload["error"]["details"]["preview_error"]["code"],
            json!(expected_preview_error)
        );
        assert_eq!(export_content.len(), 1);
        assert!(!branch.media.join(&export_rel).exists(), "{state}: stale mp4 was exported");

        // 5. proof=changed replay must not read the stale file or return an image.
        let replay = client.project_task(&folder, "apply_edit", Some(input.clone()), false);
        if state == "failed" {
            let (replay_payload, replay_content) = tool_business_error(
                replay,
                &["preview_failed"],
                "failed: proof replay",
            );
            check_commit(&replay_payload, Some(request_id), v2_id, 2, true, "failed");
            assert_eq!(replay_payload["images_omitted"], json!(true));
            assert_eq!(replay_payload["images_omitted_reason"], json!("preview_not_playable"));
            assert_eq!(replay_payload["retrieval"]["action"], json!("preview"));
            assert_eq!(replay_payload["retrieval"]["input"]["retry"], json!(true));
            assert_eq!(replay_content.len(), 1);
            assert_eq!(replay_content[0]["type"], json!("text"));
        } else {
            let (replay_payload, replay_content) = tool_ok(
                replay,
                &format!("{state}: proof replay"),
            );
            check_commit(&replay_payload, Some(request_id), v2_id, 2, true, state);
            assert_eq!(replay_payload["images_omitted"], json!(true));
            assert_eq!(replay_payload["images_omitted_reason"], json!("preview_not_playable"));
            assert_eq!(replay_payload["retrieval"]["action"], json!("preview"));
            assert_eq!(replay_payload["retrieval"]["input"]["retry"], json!(true));
            assert_eq!(replay_content.len(), 1);
            assert_eq!(replay_content[0]["type"], json!("text"));
        }
        assert_eq!(manifest_bytes(&branch.data, pid), manifest_before);
        assert_eq!(fs::read(&preview_path).unwrap(), preview_before);

        // 6. Explicit retry fixes the same UUID through B02 worker; Playable
        //    services (query/view_frames/export) resume with the new preview.
        let retried = client
            .project_task(
                &folder,
                "preview",
                Some(json!({"version": v2_id.to_string(), "project_id": pid.to_string(), "retry": true})),
                false,
            )
            .expect_ok(&format!("{state}: preview retry"));
        assert_eq!(retried["result"]["version"]["id"], json!(v2_id.to_string()));
        assert_eq!(retried["result"]["preview_status"]["state"], json!("playable"));
        assert_eq!(retried["result"]["preview_changed"], json!(true));
        assert_eq!(retried["result"]["state_before"], json!(state));
        assert_eq!(retried["result"]["preview_report"]["outcome"], json!(
            if state == "failed" { "retried" } else { "generated" }
        ));
        let recovered_manifest = read_manifest(&branch.data, pid);
        assert_eq!(recovered_manifest["revisions"].as_array().unwrap().len(), 2);
        assert_eq!(recovered_manifest["current"], json!(v2_id.to_string()));
        assert_eq!(recovered_manifest["previews"][v2_id.to_string()]["state"], json!("playable"));
        assert_eq!(turn_count(&recovered_manifest), turns);

        let query = client
            .project_task(&folder, "preview", Some(json!({"version": "v2"})), false)
            .expect_ok(&format!("{state}: playable query after retry"));
        assert_eq!(query["result"]["preview_status"]["state"], json!("playable"));
        assert_eq!(query["result"]["version"]["id"], json!(v2_id.to_string()));
        assert_eq!(
            query["result"]["video_path"],
            json!(preview_path.canonicalize().expect("resolve recovered preview"))
        );
        let (frames, frames_content) = tool_ok(
            client.project_task(
                &folder,
                "view_frames",
                Some(json!({"target": "timeline", "id": v2_id.to_string(), "frames": [0]})),
                false,
            ),
            &format!("{state}: playable view_frames after retry"),
        );
        assert_eq!(frames["result"]["id"], json!(v2_id.to_string()));
        assert_eq!(frames_content.len(), 2);
        assert_eq!(frames_content[1]["type"], json!("image"));
        let export_rel = format!("state-gate-{state}-after.mp4");
        let export = client
            .project_task(
                &folder,
                "export",
                Some(json!({"format": "mp4", "version": v2_id.to_string(), "path": export_rel})),
                false,
            )
            .expect_ok(&format!("{state}: playable export after retry"));
        assert_eq!(export["result"]["version"]["id"], json!(v2_id.to_string()));
        assert!(branch.media.join(&export_rel).is_file());
        assert_clean(client.finish());
        // Restore the original regular preview file for the next state case.
        fs::remove_file(&preview_path).expect("remove recovered preview");
        fs::write(&preview_path, &original_preview_bytes).unwrap();
    }

    // Legacy project compatibility: no explicit previews record with a regular
    // non-symlink file derives Playable and remains serviceable.
    let mut project: Value = serde_json::from_slice(&fs::read(&project_path).unwrap()).unwrap();
    project["previews"] = json!({});
    project["preview_tasks"] = json!({});
    fs::write(&project_path, serde_json::to_vec_pretty(&project).unwrap()).unwrap();
    let mut client = Client::spawn(&branch.data, "state-gate-legacy");
    client.initialize();
    let legacy_query = client
        .project_task(&folder, "preview", Some(json!({"version": "v2"})), false)
        .expect_ok("legacy preview query");
    assert_eq!(legacy_query["result"]["preview_status"]["state"], json!("playable"));
    assert_eq!(legacy_query["result"]["version"]["id"], json!(v2_id.to_string()));
    let (_legacy_frames, legacy_content) = tool_ok(
        client.project_task(
            &folder,
            "view_frames",
            Some(json!({"target": "timeline", "id": v2_id.to_string(), "frames": [0]})),
            false,
        ),
        "legacy view_frames",
    );
    assert_eq!(legacy_content.len(), 2);
    assert_eq!(legacy_content[1]["type"], json!("image"));
    let manifest = read_manifest(&branch.data, pid);
    assert_eq!(manifest["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(turn_count(&manifest), turns);
    assert_clean(client.finish());
}

// ---------------------------------------------------------------------------
// TOCTOU hardening: FFmpeg wrapper swaps preview after check/before open;
// MCP must read only its private staged copy and clean it up.
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn r03_toctou_ffmpeg_swap_reads_private_staged_copy_and_cleans_temp() {
    let branch = Branch::new();
    let mut client = Client::spawn(&branch.data, "toctou-1");
    client.initialize();
    let (opened, _v1_id) = setup_v1(&mut client, &branch, true, "none");
    let pid = opened.project_id;
    let folder = opened.folder.clone();
    let request_id = "toctou-proof-req";
    let input = json!({
        "project_id": pid.to_string(),
        "request_id": request_id,
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
        "proof": "changed",
        "compact": false
    });
    let (created, created_content) = tool_ok(
        client.project_task(&folder, "apply_edit", Some(input.clone()), false),
        "create proof image baseline",
    );
    let v2_id = Uuid::parse_str(created["commit"]["revision_id"].as_str().expect("v2 id")).expect("v2 uuid");
    check_commit(&created, Some(request_id), v2_id, 2, false, "playable");
    let original_proof_image = created_content[1]["data"].as_str().expect("proof image").to_string();
    let (_, original_view_content) = tool_ok(
        client.project_task(
            &folder,
            "view_frames",
            Some(json!({"target": "timeline", "id": v2_id.to_string(), "frames": [0]})),
            false,
        ),
        "baseline timeline view",
    );
    assert_eq!(original_view_content.len(), 2);
    let original_view_image = original_view_content[1]["data"].as_str().expect("view image").to_string();
    let preview_path = branch
        .data
        .join("projects")
        .join(pid.to_string())
        .join("revisions")
        .join(v2_id.to_string())
        .join("preview.mp4");
    let original_preview_bytes = fs::read(&preview_path).expect("original preview bytes");
    let manifest_before = manifest_bytes(&branch.data, pid);
    assert_clean(client.finish());

    // Deterministic swap wrapper: before the real FFmpeg opens anything, the
    // original preview path is replaced by an external red-video symlink.
    let external_target = branch._temp.path().join("external-red.mp4");
    make_red_video(&external_target);
    let real_ffmpeg = ffmpeg_program();
    let enable_flag = branch._temp.path().join("enable-toctou-swap");
    let swapped_flag = branch._temp.path().join("toctou-swapped");
    let args_log = branch._temp.path().join("toctou-ffmpeg-args.log");
    let wrapper = branch._temp.path().join("ffmpeg-toctou.sh");
    let script = format!(
        "#!/bin/sh\n\
         printf '%s\\n' \"$*\" >> \"{}\"\n\
         if [ -e \"{}\" ] && [ ! -e \"{}\" ]; then\n\
           rm -f \"{}\"\n\
           ln -s \"{}\" \"{}\"\n\
           touch \"{}\"\n\
         fi\n\
         exec \"{}\" \"$@\"\n",
        args_log.display(),
        enable_flag.display(),
        swapped_flag.display(),
        preview_path.display(),
        external_target.display(),
        preview_path.display(),
        swapped_flag.display(),
        real_ffmpeg,
    );
    fs::write(&wrapper, script).expect("write ffmpeg wrapper");
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).expect("chmod wrapper");
    }
    fs::write(&enable_flag, "go").expect("enable swap");

    let restore_preview = || {
        remove_path_entry(&preview_path);
        fs::write(&preview_path, &original_preview_bytes).expect("restore preview");
    };
    let assert_no_staged_dirs = || {
        let leftovers = staged_preview_entries(v2_id);
        assert!(leftovers.is_empty(), "private staged preview dirs leaked: {leftovers:?}");
    };

    // 1. proof=changed replay: wrapper swaps original path during FFmpeg call;
    //    the response must still carry the original proof image from the staged copy.
    let mut client = Client::spawn_with_env(
        &branch.data,
        "toctou-proof",
        &[("FFMPEG", wrapper.to_str().expect("wrapper path"))],
    );
    client.initialize();
    let (replay, replay_content) = tool_ok(
        client.project_task(&folder, "apply_edit", Some(input.clone()), false),
        "toctou proof replay",
    );
    check_commit(&replay, Some(request_id), v2_id, 2, true, "playable");
    assert!(replay.get("images_omitted").is_none());
    assert_eq!(replay_content.len(), 2);
    assert_eq!(
        replay_content[1]["data"].as_str().expect("staged proof image"),
        original_proof_image,
        "proof replay must read the staged original, not the swapped target"
    );
    assert_eq!(manifest_bytes(&branch.data, pid), manifest_before);
    assert!(swapped_flag.is_file(), "wrapper did not swap preview during ffmpeg");
    assert!(fs::symlink_metadata(&preview_path).unwrap().file_type().is_symlink());
    assert_clean(client.finish());
    assert_no_staged_dirs();
    let args_text = fs::read_to_string(&args_log).unwrap_or_default();
    assert!(
        !args_text.contains(&preview_path.to_string_lossy().to_string()),
        "FFmpeg was given the untrusted original preview path: {args_text}"
    );
    assert!(args_text.contains("cutline-preview-stage-"), "expected private staged path in ffmpeg args: {args_text}");
    restore_preview();
    fs::remove_file(&swapped_flag).ok();

    // 2. Timeline view_frames: same wrapper swap; extracted frame must be the
    //    original timeline image from private staging, not the external red video.
    let mut client = Client::spawn_with_env(
        &branch.data,
        "toctou-view",
        &[("FFMPEG", wrapper.to_str().expect("wrapper path"))],
    );
    client.initialize();
    let (viewed, viewed_content) = tool_ok(
        client.project_task(
            &folder,
            "view_frames",
            Some(json!({"target": "timeline", "id": v2_id.to_string(), "frames": [0]})),
            false,
        ),
        "toctou view_frames",
    );
    assert_eq!(viewed["result"]["id"], json!(v2_id.to_string()));
    assert_eq!(viewed_content.len(), 2);
    assert_eq!(
        viewed_content[1]["data"].as_str().expect("staged view image"),
        original_view_image,
        "view_frames must read the staged original, not the swapped target"
    );
    assert_eq!(manifest_bytes(&branch.data, pid), manifest_before);
    assert!(swapped_flag.is_file());
    assert_clean(client.finish());
    assert_no_staged_dirs();
    restore_preview();
    fs::remove_file(&swapped_flag).ok();

    // 3. Export MP4: copies the private staged original preview bytes and cleans up.
    let mut client = Client::spawn_with_env(
        &branch.data,
        "toctou-export",
        &[("FFMPEG", wrapper.to_str().expect("wrapper path"))],
    );
    client.initialize();
    let export_rel = "toctou-export.mp4";
    let exported = client
        .project_task(
            &folder,
            "export",
            Some(json!({"format": "mp4", "version": v2_id.to_string(), "path": export_rel})),
            false,
        )
        .expect_ok("toctou export mp4");
    assert_eq!(exported["result"]["version"]["id"], json!(v2_id.to_string()));
    let exported_bytes = fs::read(branch.media.join(export_rel)).expect("exported mp4 bytes");
    assert_eq!(exported_bytes, original_preview_bytes);
    assert_eq!(fs::read(&preview_path).unwrap(), original_preview_bytes);
    assert_eq!(manifest_bytes(&branch.data, pid), manifest_before);
    assert_clean(client.finish());
    assert_no_staged_dirs();

    // 4. Transcribe timeline with wrapper: if FFmpeg runs (probe/extract), it
    //    must only see the staged path; the preview gate still accepts Playable.
    let mut client = Client::spawn_with_env(
        &branch.data,
        "toctou-transcribe",
        &[("FFMPEG", wrapper.to_str().expect("wrapper path"))],
    );
    client.initialize();
    let transcribe = client.project_task(
        &folder,
        "transcribe",
        Some(json!({"target": "timeline", "id": v2_id.to_string(), "compact": true})),
        false,
    );
    match transcribe {
        Reply::Tool { payload, .. } => {
            let code = payload.get("error").and_then(|error| error.get("code")).and_then(Value::as_str);
            assert!(
                code != Some("preview_failed") && code != Some("preview_unavailable"),
                "Playable timeline transcribe must pass preview gate: {payload}"
            );
        }
        Reply::Rpc { code, message } => panic!("transcribe RPC error {code}: {message}"),
    }
    assert_eq!(manifest_bytes(&branch.data, pid), manifest_before);
    assert_clean(client.finish());
    assert_no_staged_dirs();
    if swapped_flag.is_file() {
        restore_preview();
    }
}

// ---------------------------------------------------------------------------
// K2 job=true: commit credential on success and post-commit preview failure
// ---------------------------------------------------------------------------

#[test]
fn k2_job_true_exposes_commit_for_success_and_preview_failure_without_duplicate_version() {
    let branch = Branch::new();
    let mut client = Client::spawn(&branch.data, "k2-job-1");
    client.initialize();
    let (opened, _v1_id) = setup_v1(&mut client, &branch, true, "none");
    let pid = opened.project_id;
    let folder = opened.folder.clone();
    let asset_id = opened.asset_id.expect("asset id");

    // Async edit with proof image omitted from the job envelope while commit
    // and result stay readable.
    let request_id = "job-cut-001";
    let submit = client
        .project_task(
            &folder,
            "apply_edit",
            Some(json!({
                "project_id": pid.to_string(),
                "request_id": request_id,
                "expected_revision": "v1",
                "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
                "proof": "changed",
                "compact": false
            })),
            true,
        )
        .expect_ok("submit async edit");
    let job_id = submit["job_id"].as_str().expect("job id").to_string();
    let status = poll_project_job(&mut client, &folder, &job_id);
    assert_eq!(status["state"], json!("completed"), "job failed: {status}");
    assert!(status["error"].is_null());
    let envelope = &status["result"];
    let v2_id = Uuid::parse_str(
        envelope["commit"]["revision_id"]
            .as_str()
            .expect("job commit revision"),
    )
    .expect("v2 uuid");
    check_commit(envelope, Some(request_id), v2_id, 2, false, "playable");
    assert_eq!(envelope["ok"], json!(true));
    assert_eq!(envelope["project"]["current_revision"]["id"], json!(v2_id.to_string()));
    assert_eq!(envelope["result"]["revision"]["number"], json!(2));
    assert_eq!(envelope["images_omitted"], json!(true));
    assert_eq!(envelope["retrieval"]["action"], json!("view_frames"));
    assert_eq!(envelope["retrieval"]["input"]["id"], json!(v2_id.to_string()));
    assert_eq!(
        read_manifest(&branch.data, pid)["revisions"].as_array().unwrap().len(),
        2
    );
    assert_clean(client.finish());

    // Remove media, restart, then commit v3 via job=true: the revision commits
    // and the job result preserves the durable commit credential plus error.
    let source_media = branch
        .data
        .join("projects")
        .join(pid.to_string())
        .join("media")
        .join(format!("{asset_id}.mp4"));
    fs::remove_file(&source_media).expect("remove source media");
    let mut client = Client::spawn(&branch.data, "k2-job-2");
    client.initialize();
    let q_request = "job-preview-fail-002";
    let submit = client
        .project_task(
            &folder,
            "apply_edit",
            Some(delete_input(Some(pid), json!(v2_id.to_string()), Some(q_request), 15)),
            true,
        )
        .expect_ok("submit async failing-preview edit");
    let job_id = submit["job_id"].as_str().expect("job id").to_string();
    let status = poll_project_job(&mut client, &folder, &job_id);
    assert_eq!(status["state"], json!("completed"), "committed job: {status}");
    let envelope = &status["result"];
    assert_eq!(envelope["ok"], json!(false));
    assert_eq!(envelope["error"]["code"], json!("preview_failed"));
    let v3_id = Uuid::parse_str(
        envelope["commit"]["revision_id"]
            .as_str()
            .expect("v3 id"),
    )
    .expect("v3 uuid");
    check_commit(envelope, Some(q_request), v3_id, 3, false, "failed");
    assert_eq!(envelope["project"]["current_revision"]["id"], json!(v3_id.to_string()));
    assert_eq!(envelope["project"]["version_count"], json!(3));
    let manifest = read_manifest(&branch.data, pid);
    assert_eq!(manifest["revisions"].as_array().unwrap().len(), 3);
    assert_eq!(manifest["previews"][v3_id.to_string()]["state"], json!("failed"));

    // Restore media and retry preview; same v3 UUID becomes playable, version count stays 3.
    fs::copy(&branch.source, &source_media).expect("restore source media");
    let retry = client
        .project_task(
            &folder,
            "preview",
            Some(json!({"version": v3_id.to_string(), "retry": true})),
            false,
        )
        .expect_ok("retry v3 preview");
    assert_eq!(retry["result"]["version"]["id"], json!(v3_id.to_string()));
    assert_eq!(retry["result"]["preview_status"]["state"], json!("playable"));
    let manifest = read_manifest(&branch.data, pid);
    assert_eq!(manifest["revisions"].as_array().unwrap().len(), 3);
    assert_eq!(manifest["current"], json!(v3_id.to_string()));
    let replay = client
        .project_task(
            &folder,
            "apply_edit",
            Some(delete_input(Some(pid), json!(v2_id.to_string()), Some(q_request), 15)),
            false,
        )
        .expect_ok("sync replay after async preview recovery");
    check_commit(&replay, Some(q_request), v3_id, 3, true, "playable");
    assert_eq!(replay["project"]["version_count"], json!(3));
    assert_clean(client.finish());
}

// ---------------------------------------------------------------------------
// K2 limits: oversized image blocks keep commit + retrieval; plain oversized
// results still hit result_too_large
// ---------------------------------------------------------------------------

struct EnvelopeHandler;

impl ToolHandler for EnvelopeHandler {
    fn call<'a>(&'a self, call: ToolCall, _cancel: CancellationToken) -> ToolFuture<'a> {
        Box::pin(async move {
            match call {
                ToolCall::ProjectTask { folder, .. } => {
                    if folder == "/big_plain" {
                        return Ok(json!({"blob": "x".repeat(20_000)}));
                    }
                    let replay_image = folder == "/replay_img";
                    let revision_id = "11111111-1111-4111-8111-111111111111";
                    let envelope = json!({
                        "ok": true,
                        "command": "project.task",
                        "action": "apply_edit",
                        "project": {
                            "id": "22222222-2222-4222-8222-222222222222",
                            "version_count": 2,
                            "current_revision": {"id": revision_id, "number": 2}
                        },
                        "summary": "第 2 版",
                        "result": {"ok": true, "proof_frames": [0, 9, 10, 44]},
                        "commit": {
                            "request_id": if replay_image { "oversize-replay" } else { "oversize-img" },
                            "committed": true,
                            "revision_id": revision_id,
                            "revision_number": 2,
                            "replayed": replay_image,
                            "preview_state": "playable"
                        }
                    });
                    Ok(json!({
                        "__cutline_mcp_content": [
                            {"type": "text", "text": envelope.to_string()},
                            {"type": "image", "data": "A".repeat(100_000), "mimeType": "image/jpeg"}
                        ]
                    }))
                }
                other => panic!("unexpected call: {other:?}"),
            }
        })
    }
}


struct AsyncClient {
    writer: tokio::io::DuplexStream,
    reader: AsyncBufReader<tokio::io::DuplexStream>,
}

impl AsyncClient {
    async fn send_value(&mut self, value: &Value) {
        let mut line = serde_json::to_vec(value).expect("serialize");
        line.push(b'\n');
        self.writer.write_all(&line).await.expect("write duplex");
        self.writer.flush().await.expect("flush duplex");
    }

    async fn recv_raw(&mut self) -> String {
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(5), self.reader.read_line(&mut line))
            .await
            .expect("timeout waiting for in-process MCP line")
            .expect("read in-process MCP line");
        assert!(read > 0, "unexpected EOF from in-process MCP server");
        line.trim_end_matches(['\n', '\r']).to_string()
    }

    async fn recv(&mut self) -> Value {
        let line = self.recv_raw().await;
        serde_json::from_str(&line).unwrap_or_else(|error| {
            panic!("in-process MCP line is not JSON ({error}): {line:?}")
        })
    }
}

fn start_in_process(
    server: std::sync::Arc<McpServer>,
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

async fn in_process_rpc(client: &mut AsyncClient, id: Value, method: &str, params: Value) -> Value {
    client
        .send_value(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
        .await;
    let response = client.recv().await;
    assert_eq!(response["jsonrpc"], "2.0");
    assert_eq!(response["id"], id);
    response
}

async fn in_process_tool(
    client: &mut AsyncClient,
    id: Value,
    name: &str,
    arguments: Value,
) -> (bool, Value, String) {
    let response = in_process_rpc(
        client,
        id,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    )
    .await;
    assert!(response.get("error").is_none(), "expected tool result: {response}");
    let result = &response["result"];
    let is_error = result["isError"].as_bool().expect("isError");
    let content = result["content"].as_array().expect("content");
    let text = content[0]["text"].as_str().expect("text").to_string();
    let payload: Value = serde_json::from_str(&text).expect("tool JSON");
    let raw = response.to_string();
    (is_error, payload, raw)
}

#[tokio::test]
async fn k2_oversized_images_keep_small_commit_and_retrieval_while_limits_still_apply() {
    let config = TransportConfig {
        max_input_line_bytes: 4096,
        max_output_bytes: 4096,
        max_job_result_bytes: 4096,
        max_jobs: 8,
    };
    let server = std::sync::Arc::new(McpServer::with_handler_and_config(
        std::sync::Arc::new(EnvelopeHandler),
        config,
    ));
    let (mut client, handle) = start_in_process(server);

    let init = in_process_rpc(
        &mut client,
        json!(1),
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "b03-limits", "version": "0"}
        }),
    )
    .await;
    assert_eq!(init["result"]["serverInfo"]["name"], json!("cutline"));

    // Sync oversized image: image block omitted, commit/result/retrieval kept,
    // final JSON-RPC response within max_output_bytes, no result_too_large.
    let (is_error, payload, raw) = in_process_tool(
        &mut client,
        json!(2),
        "project_task",
        json!({"folder": "/img", "action": "transcribe", "input": {}}),
    )
    .await;
    assert!(!is_error, "oversized image must keep a readable envelope: {payload}");
    assert_eq!(payload["ok"], json!(true));
    assert_eq!(payload["commit"]["request_id"], json!("oversize-img"));
    assert_eq!(
        payload["commit"]["revision_id"],
        json!("11111111-1111-4111-8111-111111111111")
    );
    assert_eq!(payload["commit"]["committed"], json!(true));
    assert_eq!(payload["summary"], json!("第 2 版"));
    assert_eq!(payload["result"]["proof_frames"], json!([0, 9, 10, 44]));
    assert_eq!(payload["images_omitted"], json!(true));
    assert_eq!(payload["images_omitted_reason"], json!("output_too_large"));
    assert_eq!(payload["retrieval"]["tool"], json!("project_task"));
    assert_eq!(payload["retrieval"]["action"], json!("view_frames"));
    assert_eq!(
        payload["retrieval"]["input"]["id"],
        json!("11111111-1111-4111-8111-111111111111")
    );
    assert_eq!(
        payload["retrieval"]["input"]["frames"],
        json!([0, 9, 10, 44])
    );
    assert!(
        raw.len() <= config.max_output_bytes,
        "protocol response exceeded max_output_bytes: {} > {}",
        raw.len(),
        config.max_output_bytes
    );
    let response = in_process_rpc(&mut client, json!(3), "tools/call", json!({
        "name": "project_task",
        "arguments": {"folder": "/img", "action": "transcribe", "input": {}}
    }))
    .await;
    assert!(response["result"]["content"].as_array().unwrap().len() == 1);
    assert_eq!(response["result"]["isError"], json!(false));

    // Job with an oversized image: job completes with a small result envelope
    // (no content image block), commit + retrieval readable, not result_too_large.
    let (is_error, submit, _) = in_process_tool(
        &mut client,
        json!(4),
        "project_task",
        json!({"folder": "/img", "action": "transcribe", "input": {}, "job": true}),
    )
    .await;
    assert!(!is_error, "job submission failed: {submit}");
    let job_id = submit["job_id"].as_str().expect("job id").to_string();
    let mut next_id = 5u64;
    let status = loop {
        let (is_error, status, raw) = in_process_tool(
            &mut client,
            json!(next_id),
            "project_task",
            json!({"folder": "/img", "action": "job_status", "input": {"job_id": job_id}}),
        )
        .await;
        next_id += 1;
        assert!(!is_error, "job_status failed: {status}");
        assert!(raw.len() <= config.max_output_bytes);
        if matches!(
            status["state"].as_str(),
            Some("completed" | "failed" | "cancelled")
        ) {
            break status;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert_eq!(status["state"], json!("completed"), "image job must not fail: {status}");
    let envelope = &status["result"];
    assert_eq!(envelope["ok"], json!(true));
    assert_eq!(envelope["commit"]["request_id"], json!("oversize-img"));
    assert_eq!(envelope["commit"]["preview_state"], json!("playable"));
    assert_eq!(envelope["images_omitted"], json!(true));
    assert_eq!(envelope["images_omitted_reason"], json!("job_result_images_omitted"));
    assert_eq!(envelope["retrieval"]["action"], json!("view_frames"));
    let stored = serde_json::to_string(envelope).expect("serialize job envelope");
    assert!(
        stored.len() <= config.max_job_result_bytes,
        "stored job result exceeded max_job_result_bytes: {} > {}",
        stored.len(),
        config.max_job_result_bytes
    );

    // Replay with proof_frames + oversized image keeps replayed=true commit,
    // omission metadata and executable view_frames retrieval within limits.
    let (is_error, replay_payload, replay_raw) = in_process_tool(
        &mut client,
        json!(next_id),
        "project_task",
        json!({"folder": "/replay_img", "action": "transcribe", "input": {}}),
    )
    .await;
    next_id += 1;
    assert!(!is_error, "oversized replay image must keep envelope: {replay_payload}");
    assert_eq!(replay_payload["commit"]["replayed"], json!(true));
    assert_eq!(replay_payload["commit"]["request_id"], json!("oversize-replay"));
    assert_eq!(replay_payload["result"]["proof_frames"], json!([0, 9, 10, 44]));
    assert_eq!(replay_payload["images_omitted"], json!(true));
    assert_eq!(replay_payload["images_omitted_reason"], json!("output_too_large"));
    assert_eq!(replay_payload["retrieval"]["action"], json!("view_frames"));
    assert_eq!(
        replay_payload["retrieval"]["input"]["id"],
        json!("11111111-1111-4111-8111-111111111111")
    );
    assert_eq!(
        replay_payload["retrieval"]["input"]["frames"],
        json!([0, 9, 10, 44])
    );
    assert!(replay_raw.len() <= config.max_output_bytes);

    // Plain oversized results still become structured result_too_large (sync
    // and job), proving the limits were not weakened.
    let (is_error, payload, _) = in_process_tool(
        &mut client,
        json!(next_id),
        "project_task",
        json!({"folder": "/big_plain", "action": "transcribe", "input": {}}),
    )
    .await;
    next_id += 1;
    assert!(is_error);
    assert_eq!(payload["error"]["code"], json!("result_too_large"));

    let (is_error, submit, _) = in_process_tool(
        &mut client,
        json!(next_id),
        "project_task",
        json!({"folder": "/big_plain", "action": "transcribe", "input": {}, "job": true}),
    )
    .await;
    next_id += 1;
    assert!(!is_error, "job submit failed: {submit}");
    let job_id = submit["job_id"].as_str().expect("job id").to_string();
    let status = loop {
        let (is_error, status, _) = in_process_tool(
            &mut client,
            json!(next_id),
            "project_task",
            json!({"folder": "/big_plain", "action": "job_status", "input": {"job_id": job_id}}),
        )
        .await;
        next_id += 1;
        assert!(!is_error);
        if matches!(
            status["state"].as_str(),
            Some("completed" | "failed" | "cancelled")
        ) {
            break status;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert_eq!(status["state"], json!("failed"));
    assert_eq!(status["error"]["code"], json!("result_too_large"));
    assert!(status["result"].is_null());

    drop(client);
    let served = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("timeout awaiting EOF")
        .expect("server join");
    assert!(served.is_ok(), "server exit error: {served:?}");
}
