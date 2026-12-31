//! B04 R04 export safety and workspace reopen regression tests over the real
//! stdio MCP server.
//!
//! Every fixture is a fresh temporary workspace/data pair. Assertions capture
//! the before/after tree (entries, byte lengths, SHA-256), project manifest
//! bytes/counts and fixed-version preview identity. No test modifies a real
//! user directory or commits changes to project history except through the
//! explicit apply_edit setup step.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead as _, BufReader, Read as _, Write as _},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use cutline::{
    export::package::{validate_fcpxml_export_text, validate_srt_export_text},
    session::publish::{DIRECTORY_LOCK_FILE, sha256_hex},
};
use serde_json::{Map, Value, json};

const TEST_DEADLINE: Duration = Duration::from_secs(90);
const REQUEST_DEADLINE: Duration = Duration::from_secs(40);

// ---------------------------------------------------------------------------
// Real stdio MCP client
// ---------------------------------------------------------------------------

struct StdioClient {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    stdout_thread: Option<thread::JoinHandle<Vec<String>>>,
    stderr_thread: Option<thread::JoinHandle<String>>,
    deadline: Instant,
    next_id: u64,
}

impl StdioClient {
    fn spawn(data: &Path, extra_env: &[(&str, &str)]) -> Self {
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
            command.env(*key, *value);
        }
        command
            .args(["mcp", "serve", "--data"])
            .arg(data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn cutline mcp serve");
        let stdin = child.stdin.take().expect("child stdin");
        let stdout = child.stdout.take().expect("child stdout");
        let mut stderr = child.stderr.take().expect("child stderr");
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
            next_id: 1,
        }
    }

    fn remaining(&self) -> Duration {
        self.deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_else(|| panic!("B04 test exceeded total deadline {TEST_DEADLINE:?}"))
    }

    fn send_value(&mut self, value: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        writeln!(stdin, "{value}").expect("write JSON-RPC line");
        stdin.flush().expect("flush JSON-RPC line");
    }

    fn recv_line(&mut self) -> String {
        let wait = self.remaining().min(REQUEST_DEADLINE);
        self.lines
            .recv_timeout(wait)
            .unwrap_or_else(|_| panic!("timed out waiting for MCP response after {wait:?}"))
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send_value(&request);
        let line = self.recv_line();
        let response: Value = serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("stdout is not JSON ({error}): {line:?}"));
        assert_eq!(response["id"], json!(id), "response id mismatch: {response}");
        response
    }

    fn initialize(&mut self) {
        let response = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "b04-export-safety", "version": "0"}
            }),
        );
        assert_eq!(response["result"]["serverInfo"]["name"], "cutline");
        self.send_value(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }));
    }

    fn tool_response(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name": name, "arguments": arguments}))
    }

    fn tool(&mut self, name: &str, arguments: Value) -> (bool, Value, Value) {
        let response = self.tool_response(name, arguments);
        assert!(
            response.get("error").is_none(),
            "expected tool result, got JSON-RPC error: {response}"
        );
        let result = response["result"].clone();
        let is_error = result["isError"].as_bool().expect("tools/call result.isError");
        let content = result["content"].clone();
        let text = content[0]["text"].as_str().expect("first content text");
        let payload: Value = serde_json::from_str(text).expect("tool text payload JSON");
        (is_error, payload, response)
    }

    fn finish(mut self) -> Finished {
        drop(self.stdin.take());
        let wait = self.remaining();
        let status = {
            let child = self.child.as_mut().expect("child present");
            let started = Instant::now();
            loop {
                match child.try_wait().expect("try_wait child") {
                    Some(status) => break status,
                    None if started.elapsed() >= wait => {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!("server did not exit within {wait:?} after EOF");
                    }
                    None => thread::sleep(Duration::from_millis(10)),
                }
            }
        };
        self.child = None;
        let lines = self
            .stdout_thread
            .take()
            .expect("stdout thread")
            .join()
            .expect("stdout join");
        let stderr = self
            .stderr_thread
            .take()
            .expect("stderr thread")
            .join()
            .expect("stderr join");
        Finished { status, lines, stderr }
    }
}

impl Drop for StdioClient {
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

struct Finished {
    status: ExitStatus,
    lines: Vec<String>,
    stderr: String,
}

impl Finished {
    fn assert_clean_success(&self) {
        assert!(
            self.status.success(),
            "server exited with {:?}; stderr={:?}",
            self.status,
            self.stderr
        );
        assert!(self.stderr.is_empty(), "stderr must be quiet by default: {:?}", self.stderr);
        assert!(!self.lines.is_empty(), "expected protocol responses on stdout");
        for line in &self.lines {
            let value: Value = serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("stdout line not JSON ({error}): {line:?}"));
            assert_eq!(value["jsonrpc"], "2.0", "non protocol stdout line: {line:?}");
        }
    }
}

// ---------------------------------------------------------------------------
// Fixtures and snapshots
// ---------------------------------------------------------------------------

fn canonical_string(path: &Path) -> String {
    path.canonicalize()
        .expect("canonical path")
        .to_str()
        .expect("utf8 path")
        .to_string()
}

fn run_capture_with_timeout(
    command: &mut Command,
    label: &str,
    limit: Duration,
) -> (ExitStatus, Vec<u8>, Vec<u8>) {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .unwrap_or_else(|error| panic!("{label}: spawn failed: {error}"));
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
    let started = Instant::now();
    let status = loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => break status,
            None if started.elapsed() >= limit => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{label}: timed out after {limit:?}");
            }
            None => thread::sleep(Duration::from_millis(10)),
        }
    };
    let stdout = out_thread.join().expect("stdout join");
    let stderr = err_thread.join().expect("stderr join");
    (status, stdout, stderr)
}

fn make_clip(path: &Path) {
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
    let (status, _, stderr) =
        run_capture_with_timeout(&mut command, "ffmpeg make clip", Duration::from_secs(60));
    assert!(status.success(), "ffmpeg failed: {}", String::from_utf8_lossy(&stderr));
    assert!(path.is_file(), "clip was not created: {}", path.display());
}

fn probe_video_frames(path: &Path) -> i64 {
    let mut command = Command::new("ffprobe");
    command.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-count_frames",
        "-show_entries",
        "stream=nb_read_frames",
        "-of",
        "default=nokey=1:noprint_wrappers=1",
    ]);
    command.arg(path);
    let (status, stdout, stderr) =
        run_capture_with_timeout(&mut command, "ffprobe frames", Duration::from_secs(30));
    assert!(
        status.success(),
        "ffprobe failed for {}: {}",
        path.display(),
        String::from_utf8_lossy(&stderr)
    );
    String::from_utf8_lossy(&stdout)
        .trim()
        .lines()
        .next()
        .expect("ffprobe frames line")
        .trim()
        .parse::<i64>()
        .expect("numeric frame count")
}

fn decode_video_file(path: &Path) {
    let mut command = Command::new("ffmpeg");
    command.args(["-hide_banner", "-loglevel", "error", "-i"]);
    command.arg(path);
    command.args(["-f", "null", "-"]);
    let (status, _, stderr) =
        run_capture_with_timeout(&mut command, "ffmpeg decode", Duration::from_secs(30));
    assert!(
        status.success(),
        "exported video failed to decode ({}): {}",
        path.display(),
        String::from_utf8_lossy(&stderr)
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TreeEntry {
    Dir,
    File {
        len: usize,
        sha256: String,
        readonly: bool,
    },
    Symlink {
        target: PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TreeSnapshot {
    entries: BTreeMap<String, TreeEntry>,
}

fn snapshot_tree(root: &Path) -> TreeSnapshot {
    fn walk(root: &Path, current: &Path, out: &mut BTreeMap<String, TreeEntry>) {
        let mut children: Vec<PathBuf> = fs::read_dir(current)
            .unwrap_or_else(|error| panic!("read_dir {}: {error}", current.display()))
            .map(|entry| entry.expect("dir entry").path())
            .collect();
        children.sort();
        for path in children {
            let relative = path
                .strip_prefix(root)
                .expect("strip root")
                .to_string_lossy()
                .replace('\\', "/");
            let metadata = fs::symlink_metadata(&path).expect("symlink_metadata");
            if metadata.file_type().is_symlink() {
                let target = fs::read_link(&path).expect("read_link");
                out.insert(relative, TreeEntry::Symlink { target });
            } else if metadata.is_dir() {
                out.insert(format!("{relative}/"), TreeEntry::Dir);
                walk(root, &path, out);
            } else {
                let bytes = fs::read(&path).expect("read file for snapshot");
                out.insert(
                    relative,
                    TreeEntry::File {
                        len: bytes.len(),
                        sha256: sha256_hex(&bytes),
                        readonly: metadata.permissions().readonly(),
                    },
                );
            }
        }
    }
    let mut entries = BTreeMap::new();
    if root.exists() {
        walk(root, root, &mut entries);
    }
    TreeSnapshot { entries }
}

fn tree_diff(before: &TreeSnapshot, after: &TreeSnapshot) -> String {
    let keys: BTreeSet<&String> = before.entries.keys().chain(after.entries.keys()).collect();
    let mut lines = Vec::new();
    for key in keys {
        match (before.entries.get(key), after.entries.get(key)) {
            (None, Some(added)) => lines.push(format!("+ {key} {added:?}")),
            (Some(removed), None) => lines.push(format!("- {key} {removed:?}")),
            (Some(old), Some(new)) if old != new => {
                lines.push(format!("~ {key}: {old:?} -> {new:?}"))
            }
            _ => {}
        }
    }
    if lines.is_empty() {
        "<no tree changes>".to_string()
    } else {
        lines.join("\n")
    }
}

fn assert_tree_unchanged(before: &TreeSnapshot, after: &TreeSnapshot, context: &str) {
    assert_eq!(
        before,
        after,
        "{context}: tree changed:\n{}",
        tree_diff(before, after)
    );
}

fn assert_no_temp_entries(root: &Path, context: &str) {
    let tree = snapshot_tree(root);
    for key in tree.entries.keys() {
        let name = key.rsplit('/').next().unwrap_or(key);
        // The Windows publisher keeps its directory coordination file so
        // simultaneous writers always lock the same file.
        if cfg!(windows) && name == DIRECTORY_LOCK_FILE {
            let meta = fs::symlink_metadata(root.join(key)).unwrap();
            assert!(meta.is_file() && meta.len() == 0, "unexpected lock: {key}");
            continue;
        }
        assert!(
            !name.starts_with(".staging-")
                && !name.starts_with(".tmp")
                && !name.contains(".tmp")
                && !name.starts_with(".incoming-")
                && name != DIRECTORY_LOCK_FILE,
            "{context}: unexpected transient entry {key}"
        );
    }
}

fn manifest_path(data: &Path, project_id: &str) -> PathBuf {
    data.join("projects").join(project_id).join("project.json")
}

fn read_manifest(data: &Path, project_id: &str) -> (Vec<u8>, Value) {
    let bytes = fs::read(manifest_path(data, project_id)).expect("read project.json");
    let value: Value = serde_json::from_slice(&bytes).expect("parse project.json");
    (bytes, value)
}

fn manifest_counts(manifest: &Value) -> (usize, usize, Option<u64>) {
    let assets = manifest["assets"].as_array().map(Vec::len).unwrap_or(0);
    let revisions = manifest["revisions"].as_array().map(Vec::len).unwrap_or(0);
    let current_number = manifest["current"].as_str().and_then(|current| {
        manifest["revisions"]
            .as_array()
            .and_then(|revisions| {
                revisions
                    .iter()
                    .find(|revision| revision["id"].as_str().is_some_and(|id| id == current))
            })
            .and_then(|revision| revision["number"].as_u64())
    });
    (assets, revisions, current_number)
}

fn manifest_asset_signature(manifest: &Value) -> Vec<(String, String)> {
    manifest["assets"]
        .as_array()
        .map(|assets| {
            assets
                .iter()
                .map(|asset| {
                    (
                        asset["id"].as_str().unwrap_or_default().to_string(),
                        asset["name"].as_str().unwrap_or_default().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn project_dir(data: &Path, project_id: &str) -> PathBuf {
    data.join("projects").join(project_id)
}

fn preview_path(data: &Path, project_id: &str, revision_id: &str) -> PathBuf {
    project_dir(data, project_id)
        .join("revisions")
        .join(revision_id)
        .join("preview.mp4")
}

fn folder_arg(workspace: &Path) -> String {
    canonical_string(workspace)
}

fn open_project(client: &mut StdioClient, workspace: &Path) -> Value {
    let (is_error, payload, _) = client.tool(
        "project_task",
        json!({"folder": folder_arg(workspace), "action": "open"}),
    );
    assert!(!is_error, "project open failed: {payload}");
    payload
}

fn import_relative(
    client: &mut StdioClient,
    workspace: &Path,
    relative: &str,
    name: &str,
) -> Value {
    let (is_error, payload, _) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(workspace),
            "action": "import",
            "input": {"kind": "video", "path": relative, "name": name}
        }),
    );
    assert!(!is_error, "import {relative} failed: {payload}");
    payload
}

fn apply_v1(client: &mut StdioClient, workspace: &Path, caption: &str) -> Value {
    let (is_error, payload, _) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(workspace),
            "action": "apply_edit",
            "input": {
                "expected_revision": null,
                "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 50}],
                "captions": [
                    {"start_frame": 0, "end_frame": 25, "text": caption},
                    {"start_frame": 25, "end_frame": 50, "text": "第二句 空格 #1 100%"}
                ],
                "proof": "none",
                "compact": true
            }
        }),
    );
    assert!(!is_error, "apply_edit v1 failed: {payload}");
    payload
}

fn export_input(
    format: &str,
    version: Option<&str>,
    path: Option<&str>,
    overwrite: Option<bool>,
) -> Value {
    let mut map = Map::new();
    map.insert("format".into(), json!(format));
    if let Some(version) = version {
        map.insert("version".into(), json!(version));
    }
    if let Some(path) = path {
        map.insert("path".into(), json!(path));
    }
    if let Some(overwrite) = overwrite {
        map.insert("overwrite".into(), json!(overwrite));
    }
    Value::Object(map)
}

fn export_call(
    client: &mut StdioClient,
    workspace: &Path,
    format: &str,
    version: Option<&str>,
    path: Option<&str>,
    overwrite: Option<bool>,
) -> (bool, Value, Value) {
    client.tool(
        "project_task",
        json!({
            "folder": folder_arg(workspace),
            "action": "export",
            "input": export_input(format, version, path, overwrite)
        }),
    )
}

fn expect_export_ok(
    client: &mut StdioClient,
    workspace: &Path,
    format: &str,
    version: Option<&str>,
    path: Option<&str>,
    overwrite: Option<bool>,
) -> Value {
    let (is_error, payload, _) =
        export_call(client, workspace, format, version, path, overwrite);
    assert!(
        !is_error,
        "export {format} {path:?} failed: {payload}"
    );
    payload
}

fn expect_export_error_response(
    client: &mut StdioClient,
    workspace: &Path,
    format: &str,
    version: Option<&str>,
    path: Option<&str>,
    overwrite: Option<bool>,
    code: &str,
) -> (Value, Value) {
    let (is_error, payload, response) =
        export_call(client, workspace, format, version, path, overwrite);
    assert!(
        is_error,
        "export {format} {path:?} should fail with {code}: {payload}"
    );
    assert_eq!(payload["ok"], false);
    assert_eq!(
        payload["error"]["code"], code,
        "unexpected error code for {format} {path:?}: {payload}"
    );
    assert!(
        payload["error"]["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "error message must be non-empty: {payload}"
    );
    (payload, response)
}

fn expect_export_error(
    client: &mut StdioClient,
    workspace: &Path,
    format: &str,
    version: Option<&str>,
    path: Option<&str>,
    overwrite: Option<bool>,
    code: &str,
) -> Value {
    expect_export_error_response(client, workspace, format, version, path, overwrite, code).0
}

fn assert_response_has_no_abs_paths(
    response: &Value,
    forbidden: &[(&str, String)],
    label: &str,
) {
    let text = response.to_string();
    for (name, needle) in forbidden {
        assert!(
            !text.contains(needle),
            "{label}: error response leaked {name} ({needle:?}): {text}"
        );
    }
}

fn assert_json_no_text_markers(
    value: &Value,
    markers: &[(&str, String)],
    label: &str,
) {
    match value {
        Value::String(text) => {
            for (name, needle) in markers {
                assert!(
                    !text.contains(needle),
                    "{label}: leaked {name} ({needle:?}) in {text:?}"
                );
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_json_no_text_markers(item, markers, label);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                for (name, needle) in markers {
                    assert!(
                        !key.contains(needle),
                        "{label}: leaked {name} ({needle:?}) in key {key:?}"
                    );
                }
                assert_json_no_text_markers(item, markers, label);
            }
        }
        _ => {}
    }
}

fn export_ledger_path(data: &Path, project_id: &str) -> PathBuf {
    project_dir(data, project_id).join("export_ledger.json")
}

fn read_export_ledger_file(data: &Path, project_id: &str) -> Value {
    let bytes = fs::read(export_ledger_path(data, project_id)).expect("read export ledger");
    serde_json::from_slice(&bytes).expect("parse export ledger")
}

fn assert_no_ledger_temp(project_dir: &Path, context: &str) {
    if let Ok(entries) = fs::read_dir(project_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            assert!(
                !name.starts_with(".export-ledger-"),
                "{context}: leftover export ledger temp file {name}"
            );
        }
    }
}

struct SeededV1 {
    client: StdioClient,
    workspace: PathBuf,
    data: PathBuf,
    project_id: String,
    revision_id: String,
    workspace_clip: PathBuf,
    v1_caption: String,
}

fn seed_v1(temp: &Path, workspace_name: &str, data_name: &str) -> SeededV1 {
    let workspace = temp.join(workspace_name);
    fs::create_dir_all(&workspace).expect("create workspace");
    let data = temp.join(data_name);
    let source = temp.join("测试 源 视频 #1 100%.mp4");
    make_clip(&source);

    let mut client = StdioClient::spawn(&data, &[]);
    client.initialize();
    let opened = open_project(&mut client, &workspace);
    let project_id = opened["project"]["id"]
        .as_str()
        .expect("project id")
        .to_string();

    let relative_dir = "素材 目录 #1 100%";
    fs::create_dir_all(workspace.join(relative_dir)).expect("create relative dir");
    let workspace_clip = workspace.join(relative_dir).join("clip 素材 #1 100%.mp4");
    fs::copy(&source, &workspace_clip).expect("copy clip into workspace");
    let imported = import_relative(
        &mut client,
        &workspace,
        "素材 目录 #1 100%/clip 素材 #1 100%.mp4",
        "测试 素材 #1 100%",
    );
    assert_eq!(imported["result"]["alias"], "a1");

    let v1_caption = "第一句 #1 100% 空格".to_string();
    let edited = apply_v1(&mut client, &workspace, &v1_caption);
    assert_eq!(edited["project"]["current_revision"]["number"], 1);
    assert_eq!(edited["project"]["version_count"], 1);
    let revision_id = edited["project"]["current_revision"]["id"]
        .as_str()
        .expect("v1 id")
        .to_string();

    SeededV1 {
        client,
        workspace,
        data,
        project_id,
        revision_id,
        workspace_clip,
        v1_caption,
    }
}

fn set_preview_state_in_manifest(
    data: &Path,
    project_id: &str,
    revision_id: &str,
    state: &str,
) -> Vec<u8> {
    let path = manifest_path(data, project_id);
    let mut value: Value =
        serde_json::from_slice(&fs::read(&path).expect("read manifest")).expect("manifest JSON");
    value["previews"][revision_id] = match state {
        "failed" => json!({
            "state": "failed",
            "error": {"code": "render_failed", "message": "simulated preview failure"}
        }),
        "saved" => json!({"state": "saved"}),
        "playable" => json!({"state": "playable"}),
        other => panic!("unsupported preview state {other}"),
    };
    let bytes = serde_json::to_vec(&value).expect("serialize manifest");
    fs::write(&path, &bytes).expect("write manifest");
    bytes
}

// ---------------------------------------------------------------------------
// 1. Relative Chinese/special paths, default conflict, allowed explicit
//    overwrite, fixed version content and tree evidence
// ---------------------------------------------------------------------------

#[test]
fn normal_relative_special_paths_default_conflict_and_explicit_overwrite() {
    let temp = tempfile::tempdir().expect("tempdir");
    let source_outside = temp.path().join("sources 源 #1 100%").join("source.mp4");
    make_clip(&source_outside);

    let workspace = temp.path().join("工作区 A #1 100%");
    fs::create_dir_all(workspace.join("素材 目录 #1 100%")).expect("workspace");
    let ordinary = workspace.join("普通 文稿 #1 100%.txt");
    let ordinary_bytes = "普通中文文稿，不得被导出内容泄露或覆盖 A-ORDINARY\n".as_bytes().to_vec();
    fs::write(&ordinary, &ordinary_bytes).expect("write ordinary doc");

    let old_relative = "既有交付/旧 字幕 #1 100%.srt";
    let old_target = workspace.join(old_relative);
    fs::create_dir_all(old_target.parent().expect("old parent")).expect("old delivery dir");
    let old_bytes = b"OLD-DELIVERY-BYTES-B04 #1 100% DO NOT TOUCH\n".to_vec();
    fs::write(&old_target, &old_bytes).expect("write old delivery");

    let data = temp.path().join("data A");
    let mut client = StdioClient::spawn(&data, &[]);
    client.initialize();
    let opened = open_project(&mut client, &workspace);
    let project_id = opened["project"]["id"].to_string();
    let project_id = project_id.trim_matches('"').to_string();

    let clip_relative = "素材 目录 #1 100%/clip 素材 #1 100%.mp4";
    let workspace_clip = workspace.join(clip_relative);
    fs::copy(&source_outside, &workspace_clip).expect("copy source into workspace");
    let clip_bytes_before = fs::read(&workspace_clip).expect("read clip");
    import_relative(
        &mut client,
        &workspace,
        clip_relative,
        "测试 素材 #1 100%",
    );
    let v1_caption = "第一句 #1 100% 空格".to_string();
    let edited = apply_v1(&mut client, &workspace, &v1_caption);
    let v1_id = edited["project"]["current_revision"]["id"]
        .as_str()
        .expect("v1 id")
        .to_string();
    let (manifest_v1_bytes, manifest_v1) = read_manifest(&data, &project_id);
    assert_eq!(manifest_counts(&manifest_v1), (1, 1, Some(1)));

    let export_dir = "导出 新目录/子 #1 100%";
    let srt_relative = format!("{export_dir}/字幕 #1 100%.srt");
    let fcpxml_relative = format!("{export_dir}/时间线 #1 100%.fcpxml");
    let mp4_relative = format!("{export_dir}/成片 #1 100%.mp4");
    let before_exports = snapshot_tree(&workspace);

    let srt = expect_export_ok(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(&srt_relative),
        None,
    );
    assert_eq!(srt["result"]["relative_path"], srt_relative);
    assert_eq!(srt["result"]["version"]["id"], v1_id);
    assert_eq!(srt["result"]["version"]["number"], 1);
    let srt_bytes = srt["result"]["bytes"].as_u64().expect("srt bytes") as usize;
    let srt_path = workspace.join(&srt_relative);
    let srt_text = fs::read_to_string(&srt_path).expect("read srt");
    assert!(srt_text.contains(&v1_caption));
    assert_eq!(fs::metadata(&srt_path).unwrap().len() as usize, srt_bytes);
    assert_eq!(
        validate_srt_export_text(&srt_text).expect("valid SRT").cue_count,
        2
    );

    let fcpxml = expect_export_ok(
        &mut client,
        &workspace,
        "fcpxml",
        Some("v1"),
        Some(&fcpxml_relative),
        None,
    );
    assert_eq!(fcpxml["result"]["relative_path"], fcpxml_relative);
    assert_eq!(fcpxml["result"]["version"]["id"], v1_id);
    let fcpxml_text = fs::read_to_string(workspace.join(&fcpxml_relative)).expect("read fcpxml");
    assert!(fcpxml_text.contains(&v1_caption));
    validate_fcpxml_export_text(&fcpxml_text).expect("valid FCPXML");

    let mp4 = expect_export_ok(
        &mut client,
        &workspace,
        "mp4",
        Some("v1"),
        Some(&mp4_relative),
        None,
    );
    assert_eq!(mp4["result"]["relative_path"], mp4_relative);
    assert_eq!(mp4["result"]["version"]["id"], v1_id);
    assert_eq!(mp4["result"]["version"]["number"], 1);
    let mp4_path = workspace.join(&mp4_relative);
    assert_eq!(probe_video_frames(&mp4_path), 50);
    decode_video_file(&mp4_path);
    let preview = preview_path(&data, &project_id, &v1_id);
    let preview_bytes = fs::read(&preview).expect("read fixed v1 preview");
    assert_eq!(
        fs::read(&mp4_path).expect("read exported mp4"),
        preview_bytes,
        "MP4 export must be a byte-exact copy of the fixed v1 preview"
    );
    assert_eq!(mp4["result"]["source"]["kind"], "preview_copy");
    assert_eq!(mp4["result"]["source"]["revision_id"], v1_id);
    assert_eq!(mp4["result"]["source"]["revision_number"], 1);
    assert_eq!(mp4["result"]["source"]["preview_state"], "playable");
    assert_eq!(mp4["result"]["source"]["reencoded"], false);
    assert_eq!(mp4["result"]["source"]["new_version"], false);
    assert!(
        mp4["result"]["note"]
            .as_str()
            .is_some_and(|note| note.contains("未重新编码") && note.contains("未新增版本"))
    );

    // Exports only add the requested delivery tree; source clip/manifest/tree
    // outside it stay byte-identical and no temporary names remain.
    let after_exports = snapshot_tree(&workspace);
    for key in after_exports.entries.keys() {
        if before_exports.entries.contains_key(key) {
            continue;
        }
        assert!(
            key.starts_with(&format!("{export_dir}/"))
                || key == "导出 新目录/"
                || key == "导出 新目录/子 #1 100%/",
            "unexpected new workspace entry after exports: {key}"
        );
    }
    assert_no_temp_entries(&workspace, "after normal exports");
    assert_eq!(fs::read(&workspace_clip).unwrap(), clip_bytes_before);
    assert_eq!(read_manifest(&data, &project_id).0, manifest_v1_bytes);

    // Default conflict (no overwrite) for the pre-existing delivery and for
    // the freshly exported path: output_exists, byte-identical old target.
    let before_conflict = snapshot_tree(&workspace);
    let conflict = expect_export_error(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(old_relative),
        None,
        "output_exists",
    );
    assert_eq!(conflict["ok"], false);
    assert_eq!(fs::read(&old_target).unwrap(), old_bytes);
    assert_tree_unchanged(
        &before_conflict,
        &snapshot_tree(&workspace),
        "default output_exists old target",
    );
    let before_new_conflict = snapshot_tree(&workspace);
    let srt_bytes_before = fs::read(&srt_path).unwrap();
    expect_export_error(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(&srt_relative),
        Some(false),
        "output_exists",
    );
    assert_eq!(fs::read(&srt_path).unwrap(), srt_bytes_before);
    assert_tree_unchanged(
        &before_new_conflict,
        &snapshot_tree(&workspace),
        "default output_exists new target",
    );

    // Explicit overwrite cannot replace an arbitrary ordinary file or an
    // unrecorded pre-existing delivery file; both stay byte-identical.
    let before_wrong_ext = snapshot_tree(&workspace);
    expect_export_error(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some("普通 文稿 #1 100%.txt"),
        Some(true),
        "unauthorized_path",
    );
    assert_eq!(fs::read(&ordinary).unwrap(), ordinary_bytes);
    assert_tree_unchanged(
        &before_wrong_ext,
        &snapshot_tree(&workspace),
        "arbitrary ordinary file overwrite",
    );
    let before_old_unrecorded = snapshot_tree(&workspace);
    expect_export_error(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(old_relative),
        Some(true),
        "unauthorized_path",
    );
    assert_eq!(fs::read(&old_target).unwrap(), old_bytes);
    assert_tree_unchanged(
        &before_old_unrecorded,
        &snapshot_tree(&workspace),
        "unrecorded old delivery overwrite",
    );

    // Positive explicit overwrite uses a path previously exported/recorded in
    // the independent export ledger (outside the workspace tree).
    let before_overwrite = snapshot_tree(&workspace);
    let overwritten = expect_export_ok(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(&srt_relative),
        Some(true),
    );
    assert_eq!(overwritten["result"]["version"]["id"], v1_id);
    let new_srt_bytes = fs::read(&srt_path).unwrap();
    assert_eq!(new_srt_bytes, srt_bytes_before);
    assert_tree_unchanged(
        &before_overwrite,
        &snapshot_tree(&workspace),
        "recorded identical overwrite keeps workspace tree",
    );
    assert!(!workspace.join("export_ledger.json").exists());
    assert_no_ledger_temp(&project_dir(&data, &project_id), "after recorded overwrite");
    assert_eq!(fs::read(&workspace_clip).unwrap(), clip_bytes_before);
    assert_eq!(fs::read(&ordinary).unwrap(), ordinary_bytes);
    let (manifest_final_bytes, manifest_final) = read_manifest(&data, &project_id);
    assert_eq!(manifest_final_bytes, manifest_v1_bytes);
    assert_eq!(manifest_counts(&manifest_final), (1, 1, Some(1)));
    assert_no_temp_entries(&workspace, "after explicit overwrite");

    let finished = client.finish();
    finished.assert_clean_success();
}

// ---------------------------------------------------------------------------
// 2. Bound source, hardlink/symlink aliases, data dir, non-regular targets,
//    parent symlinks and escape paths are rejected without side effects
// ---------------------------------------------------------------------------

#[test]
fn protected_sources_aliases_data_nonregular_and_escape_paths_have_no_side_effects() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("工作区 B 保护 #1 100%");
        fs::create_dir_all(&workspace).expect("workspace");
        let source = workspace.join("原片 #1 100%.mp4");
        make_clip(&source);
        let source_bytes = fs::read(&source).expect("source bytes");
        let hardlink = workspace.join("别名 硬链接 #1 100%.srt");
        fs::hard_link(&source, &hardlink).expect("hardlink alias");
        let symlink_alias = workspace.join("别名 符号链接 #1 100%.srt");
        symlink(&source, &symlink_alias).expect("symlink alias");

        let data = temp.path().join("data B-protect");
        let mut client = StdioClient::spawn(&data, &[]);
        client.initialize();
        let opened = open_project(&mut client, &workspace);
        let project_id = opened["project"]["id"]
            .as_str()
            .expect("project id")
            .to_string();
        let (manifest_before, manifest_value) = read_manifest(&data, &project_id);
        assert_eq!(manifest_counts(&manifest_value).0, 1);
        apply_v1(&mut client, &workspace, "保护 第一句 #1 100%");
        let (manifest_v1, _) = read_manifest(&data, &project_id);
        assert_eq!(manifest_counts(&json_from_bytes(&manifest_v1)), (1, 1, Some(1)));

        // Outside symlink targets and data symlink targets plus decoys are set
        // up before taking the before snapshots.
        let outside = temp.path().join("范围外 目录 #1");
        fs::create_dir_all(&outside).expect("outside dir");
        let outside_link = workspace.join("外部 目录 链接");
        symlink(&outside, &outside_link).expect("outside symlink");
        let data_link = workspace.join("数据 目录 链接");
        symlink(&data, &data_link).expect("data symlink");
        let internal_dir = workspace.join("内部 真实 目录");
        fs::create_dir_all(&internal_dir).expect("internal dir");
        let internal_link = workspace.join("内部 目录 链接");
        symlink(&internal_dir, &internal_link).expect("internal symlink");
        let occupied_dir = workspace.join("占用 目录 #1");
        fs::create_dir_all(&occupied_dir).expect("occupied dir");
        let sentinel = occupied_dir.join("哨兵.txt");
        fs::write(&sentinel, b"DIRECTORY-SENTINEL-B04").expect("write sentinel");
        let outside_file = temp.path().join("outside 外部 #1.mp4");
        fs::copy(&source, &outside_file).expect("outside file");
        let data_decoy = data.join("decoy 数据 #1.mp4");
        fs::copy(&source, &data_decoy).expect("data decoy");
        let decoy_bytes = fs::read(&data_decoy).unwrap();

        let tree_before = snapshot_tree(&workspace);
        let data_tree_before = snapshot_tree(&data);
        let outside_tree_before = snapshot_tree(&outside);

        // Bound source itself (same path) and hardlink/symlink aliases.
        expect_export_error(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("原片 #1 100%.mp4"),
            Some(true),
            "unauthorized_path",
        );
        // Same-extension MP4 overwrite of the bound source is rejected by the
        // protected-source check (not merely by extension mismatch).
        expect_export_error(
            &mut client,
            &workspace,
            "mp4",
            Some("v1"),
            Some("原片 #1 100%.mp4"),
            Some(true),
            "unauthorized_path",
        );
        expect_export_error(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("别名 硬链接 #1 100%.srt"),
            Some(true),
            "unauthorized_path",
        );
        expect_export_error(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("别名 符号链接 #1 100%.srt"),
            Some(true),
            "unauthorized_path",
        );
        expect_export_error(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("占用 目录 #1"),
            Some(true),
            "unauthorized_path",
        );
        assert_eq!(fs::read(&sentinel).unwrap(), b"DIRECTORY-SENTINEL-B04");

        // Symlink parents escaping outside, into data, or aliasing an internal
        // directory are rejected before creating any missing subdirectory.
        expect_export_error(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("外部 目录 链接/新建 子目录 #1/泄漏 #1.srt"),
            None,
            "unauthorized_path",
        );
        expect_export_error(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("数据 目录 链接/泄漏 目录 #1/工程泄漏 #1.srt"),
            None,
            "unauthorized_path",
        );
        expect_export_error(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("内部 目录 链接/新建 子目录 #1/内部 #1.srt"),
            None,
            "unauthorized_path",
        );
        assert!(!outside.join("新建 子目录 #1").exists());
        assert!(!data.join("泄漏 目录 #1").exists());
        assert!(!internal_dir.join("新建 子目录 #1").exists());

        // Escape components and absolute paths.
        let absolute_target = temp.path().join("越界 绝对 #1.srt");
        for path in [
            "../越界 父目录 #1.srt".to_string(),
            "导出/../../越界 嵌套 #1.srt".to_string(),
            absolute_target.to_string_lossy().to_string(),
        ] {
            expect_export_error(
                &mut client,
                &workspace,
                "srt",
                Some("v1"),
                Some(&path),
                None,
                "unauthorized_path",
            );
        }
        assert!(!temp.path().join("越界 父目录 #1.srt").exists());
        assert!(!temp.path().join("越界 嵌套 #1.srt").exists());
        assert!(!absolute_target.exists());

        // Import decoy from data directory, outside file, parent escape and a
        // directory are rejected with no manifest/tree changes.
        for (label, path) in [
            ("data decoy", canonical_string(&data_decoy)),
            ("outside file", canonical_string(&outside_file)),
            ("parent escape", "../outside 外部 #1.mp4".to_string()),
            ("directory", canonical_string(&occupied_dir)),
            ("missing", "不存在 目录 #1/缺失 #1.mp4".to_string()),
        ] {
            let (is_error, payload, _) = client.tool(
                "project_task",
                json!({
                    "folder": folder_arg(&workspace),
                    "action": "import",
                    "input": {"kind": "video", "path": path}
                }),
            );
            assert!(is_error, "import {label} must fail: {payload}");
            assert_eq!(payload["error"]["code"], "unauthorized_path", "{label}: {payload}");
        }
        assert_eq!(fs::read(&data_decoy).unwrap(), decoy_bytes);

        assert_tree_unchanged(&tree_before, &snapshot_tree(&workspace), "protected rejections");
        assert_tree_unchanged(&outside_tree_before, &snapshot_tree(&outside), "outside dir");
        assert_eq!(read_manifest(&data, &project_id).0, manifest_v1);
        let _ = manifest_before;
        let data_after = snapshot_tree(&data);
        assert_eq!(
            data_after, data_tree_before,
            "data tree changed: {}",
            tree_diff(&data_tree_before, &data_after)
        );
        assert_eq!(fs::read(&source).unwrap(), source_bytes);
        assert_eq!(fs::read(&hardlink).unwrap(), source_bytes);

        let finished = client.finish();
        finished.assert_clean_success();
    }
}

fn json_from_bytes(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).expect("json bytes")
}

// ---------------------------------------------------------------------------
// 3. Read-only target/parent and occupied target preserve old bytes and can
//    be retried; failed directory creation cleans only this call's dirs
// ---------------------------------------------------------------------------

#[test]
fn readonly_and_busy_failures_preserve_old_targets_and_retry_cleanly() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let seeded = seed_v1(temp.path(), "工作区 C 只读 #1 100%", "data C-readonly");
        let SeededV1 {
            mut client,
            workspace,
            data,
            project_id,
            workspace_clip,
            v1_caption,
            ..
        } = seeded;
        let (manifest_v1, _) = read_manifest(&data, &project_id);
        let clip_bytes = fs::read(&workspace_clip).unwrap();

        // Read-only existing target: first record a real export, then make
        // that known export read-only; explicit overwrite must fail without
        // changing bytes/mode, and succeed after restoring writability.
        let target = workspace.join("只读 目标 #1.srt");
        expect_export_ok(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("只读 目标 #1.srt"),
            None,
        );
        let old_bytes = fs::read(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o444)).unwrap();
        let before_target = snapshot_tree(&workspace);
        expect_export_error(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("只读 目标 #1.srt"),
            Some(true),
            "action_failed",
        );
        assert_eq!(fs::read(&target).unwrap(), old_bytes);
        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o444);
        assert_tree_unchanged(
            &before_target,
            &snapshot_tree(&workspace),
            "readonly target failure",
        );
        assert_eq!(read_manifest(&data, &project_id).0, manifest_v1);

        // Restore writable permissions and retry the same overwrite.
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        let before_retry_ok = snapshot_tree(&workspace);
        expect_export_ok(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("只读 目标 #1.srt"),
            Some(true),
        );
        let new_target_text = fs::read_to_string(&target).unwrap();
        assert!(new_target_text.contains(&v1_caption));
        assert_eq!(fs::read(&target).unwrap(), old_bytes);
        validate_srt_export_text(&new_target_text).expect("retry overwrite valid SRT");
        assert_eq!(
            fs::read(&workspace_clip).unwrap(),
            clip_bytes,
            "retry must not touch source clip"
        );
        assert_eq!(read_manifest(&data, &project_id).0, manifest_v1);
        assert_tree_unchanged(
            &before_retry_ok,
            &snapshot_tree(&workspace),
            "recorded readonly retry overwrite",
        );
        assert_no_temp_entries(&workspace, "after readonly retry");

        // Read-only parent directory: record a real export first, then make
        // the parent read-only; overwrite fails preserving old bytes, and
        // succeeds after restoring permissions.
        let readonly_dir = workspace.join("只读 父目录 #1");
        fs::create_dir_all(&readonly_dir).unwrap();
        let parent_target = readonly_dir.join("旧 交付 #1.srt");
        expect_export_ok(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("只读 父目录 #1/旧 交付 #1.srt"),
            None,
        );
        let parent_old = fs::read(&parent_target).unwrap();
        fs::set_permissions(&readonly_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let before_parent = snapshot_tree(&workspace);
        expect_export_error(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("只读 父目录 #1/旧 交付 #1.srt"),
            Some(true),
            "action_failed",
        );
        assert_eq!(fs::read(&parent_target).unwrap(), parent_old);
        assert_tree_unchanged(
            &before_parent,
            &snapshot_tree(&workspace),
            "readonly parent failure",
        );
        assert_eq!(read_manifest(&data, &project_id).0, manifest_v1);
        fs::set_permissions(&readonly_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let before_parent_retry = snapshot_tree(&workspace);
        expect_export_ok(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("只读 父目录 #1/旧 交付 #1.srt"),
            Some(true),
        );
        assert_eq!(fs::read(&parent_target).unwrap(), parent_old);
        assert!(
            fs::read_to_string(&parent_target)
                .unwrap()
                .contains(&v1_caption)
        );
        assert_eq!(read_manifest(&data, &project_id).0, manifest_v1);
        assert_tree_unchanged(
            &before_parent_retry,
            &snapshot_tree(&workspace),
            "recorded readonly parent retry",
        );
        assert_no_temp_entries(&workspace, "after readonly parent retry");

        // Occupied target is a directory: reject, preserve sentinel, then
        // remove it and retry as a new output without overwrite.
        let occupied = workspace.join("占用 目标 #1.srt");
        fs::create_dir_all(&occupied).unwrap();
        let sentinel = occupied.join("sentinel.txt");
        fs::write(&sentinel, b"OCCUPIED-TARGET-SENTINEL B04").unwrap();
        let before_occupied = snapshot_tree(&workspace);
        expect_export_error(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("占用 目标 #1.srt"),
            Some(true),
            "unauthorized_path",
        );
        assert_eq!(fs::read(&sentinel).unwrap(), b"OCCUPIED-TARGET-SENTINEL B04");
        assert_tree_unchanged(
            &before_occupied,
            &snapshot_tree(&workspace),
            "occupied target failure",
        );
        assert_eq!(read_manifest(&data, &project_id).0, manifest_v1);
        fs::remove_dir_all(&occupied).unwrap();
        expect_export_ok(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("占用 目标 #1.srt"),
            None,
        );

        // A new target inside a read-only parent fails during staging (after
        // ledger temp preparation), leaves no workspace/ledger temp and can
        // be retried after restoring the parent permissions.
        let new_readonly_parent = workspace.join("新建 只读 父目录 #1");
        fs::create_dir_all(&new_readonly_parent).unwrap();
        fs::set_permissions(&new_readonly_parent, fs::Permissions::from_mode(0o555)).unwrap();
        let before_new_readonly = snapshot_tree(&workspace);
        expect_export_error(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("新建 只读 父目录 #1/新 字幕 #1.srt"),
            None,
            "action_failed",
        );
        assert_tree_unchanged(
            &before_new_readonly,
            &snapshot_tree(&workspace),
            "new target readonly parent failure",
        );
        assert_eq!(read_manifest(&data, &project_id).0, manifest_v1);
        assert_no_ledger_temp(
            &project_dir(&data, &project_id),
            "after new target readonly parent failure",
        );
        fs::set_permissions(&new_readonly_parent, fs::Permissions::from_mode(0o755)).unwrap();
        expect_export_ok(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("新建 只读 父目录 #1/新 字幕 #1.srt"),
            None,
        );
        assert!(
            fs::read_to_string(new_readonly_parent.join("新 字幕 #1.srt"))
                .unwrap()
                .contains(&v1_caption)
        );
        assert_eq!(read_manifest(&data, &project_id).0, manifest_v1);

        // A failure while creating missing nested parents removes only the
        // directories created by this call. Exceed both APFS's character
        // limit and ext4's byte limit for a single directory name.
        let too_long_dir = "x".repeat(256);
        let failure_path = format!("失败 新目录 #1/一级 子目录/{too_long_dir}/字幕.srt");
        let before_failure = snapshot_tree(&workspace);
        expect_export_error(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some(&failure_path),
            None,
            "action_failed",
        );
        assert_tree_unchanged(
            &before_failure,
            &snapshot_tree(&workspace),
            "failed nested directory creation",
        );
        assert_eq!(read_manifest(&data, &project_id).0, manifest_v1);
        assert_no_ledger_temp(
            &project_dir(&data, &project_id),
            "after failed nested directory creation",
        );
        // Retry with a valid nested path succeeds after the failed attempt.
        expect_export_ok(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("失败 新目录 #1/一级 子目录/字幕.srt"),
            None,
        );
        assert!(
            fs::read_to_string(
                workspace.join("失败 新目录 #1/一级 子目录/字幕.srt")
            )
            .unwrap()
            .contains(&v1_caption)
        );
        assert_eq!(read_manifest(&data, &project_id).0, manifest_v1);
        assert_no_temp_entries(&workspace, "after failed-dir retry");

        let finished = client.finish();
        finished.assert_clean_success();
    }
}

// ---------------------------------------------------------------------------
// 4. Repeated reopens after explicit import and after exports never duplicate
//    assets or rewrite the manifest; exported files are not raw material
// ---------------------------------------------------------------------------

#[test]
fn repeated_reopens_after_explicit_import_and_exports_keep_asset_inventory() {
    let temp = tempfile::tempdir().expect("tempdir");
    let seeded = seed_v1(temp.path(), "工作区 D 重开 #1 100%", "data D-reopen");
    let SeededV1 {
        mut client,
        workspace,
        data,
        project_id,
        workspace_clip,
        v1_caption,
        ..
    } = seeded;
    let (manifest_after_v1, manifest_v1) = read_manifest(&data, &project_id);
    assert_eq!(manifest_counts(&manifest_v1), (1, 1, Some(1)));
    let asset_signature = manifest_asset_signature(&manifest_v1);
    assert_eq!(asset_signature.len(), 1);
    let clip_bytes = fs::read(&workspace_clip).unwrap();

    // Reopen repeatedly in the same session: identity stable, manifest bytes
    // unchanged, asset inventory unchanged.
    for attempt in 0..3 {
        let reopened = open_project(&mut client, &workspace);
        assert_eq!(reopened["project"]["id"], project_id);
        assert_eq!(reopened["project"]["created"], false);
        assert_eq!(reopened["project"]["version_count"], 1);
        let (bytes_after, manifest_after) = read_manifest(&data, &project_id);
        assert_eq!(
            bytes_after, manifest_after_v1,
            "reopen {attempt} rewrote manifest: {:?}",
            manifest_counts(&manifest_after)
        );
        assert_eq!(manifest_counts(&manifest_after), (1, 1, Some(1)));
        assert_eq!(manifest_asset_signature(&manifest_after), asset_signature);
    }

    // Export SRT + MP4 into the workspace, delete the original workspace clip,
    // then reopen from the same and a fresh client process.
    expect_export_ok(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some("导出 交付 字幕.srt"),
        None,
    );
    expect_export_ok(
        &mut client,
        &workspace,
        "mp4",
        Some("v1"),
        Some("导出 交付 成片.mp4"),
        None,
    );
    let exported_srt = fs::read(workspace.join("导出 交付 字幕.srt")).unwrap();
    let exported_mp4 = fs::read(workspace.join("导出 交付 成片.mp4")).unwrap();
    assert!(String::from_utf8_lossy(&exported_srt).contains(&v1_caption));
    assert_eq!(
        fs::read(&workspace_clip).unwrap(),
        clip_bytes,
        "reopens and exports must not modify the workspace source clip"
    );
    fs::remove_file(&workspace_clip).unwrap();

    let reopened = open_project(&mut client, &workspace);
    assert_eq!(reopened["project"]["id"], project_id);
    assert_eq!(reopened["project"]["created"], false);
    let (bytes_after_export_reopen, manifest_after_export_reopen) =
        read_manifest(&data, &project_id);
    assert_eq!(
        bytes_after_export_reopen, manifest_after_v1,
        "reopen after exports must not import delivery as raw material: {:?}",
        manifest_counts(&manifest_after_export_reopen)
    );
    assert_eq!(manifest_counts(&manifest_after_export_reopen), (1, 1, Some(1)));
    assert_eq!(
        manifest_asset_signature(&manifest_after_export_reopen),
        asset_signature
    );
    assert_eq!(fs::read(workspace.join("导出 交付 字幕.srt")).unwrap(), exported_srt);
    assert_eq!(fs::read(workspace.join("导出 交付 成片.mp4")).unwrap(), exported_mp4);

    let finished = client.finish();
    finished.assert_clean_success();

    let mut other = StdioClient::spawn(&data, &[]);
    other.initialize();
    let reopened_other = open_project(&mut other, &workspace);
    assert_eq!(reopened_other["project"]["id"], project_id);
    assert_eq!(reopened_other["project"]["created"], false);
    let (bytes_other, manifest_other) = read_manifest(&data, &project_id);
    assert_eq!(bytes_other, manifest_after_v1);
    assert_eq!(manifest_counts(&manifest_other), (1, 1, Some(1)));
    assert!(!exported_mp4.is_empty());
    let finished_other = other.finish();
    finished_other.assert_clean_success();
}

// ---------------------------------------------------------------------------
// 5. Queued fixed v1 after v2 creation; SRT/FCPXML/MP4 all identify the same
//    fixed version and content
// ---------------------------------------------------------------------------

#[test]
fn queued_v1_and_all_formats_stay_on_fixed_version_after_v2_exists() {
    let temp = tempfile::tempdir().expect("tempdir");
    let seeded = seed_v1(temp.path(), "工作区 E 固定版本 #1 100%", "data E-fixed");
    let SeededV1 {
        mut client,
        workspace,
        data,
        project_id,
        revision_id: v1_id,
        v1_caption,
        ..
    } = seeded;

    // Queue v1 SRT export to the default path, then immediately create v2.
    let (is_error, job, _) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "export",
            "job": true,
            "input": {"format": "srt", "version": "v1"}
        }),
    );
    assert!(!is_error, "queued v1 export submission failed: {job}");
    let job_id = job["job_id"].as_str().expect("job id").to_string();
    let (is_error, edited, _) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "apply_edit",
            "input": {
                "expected_revision": "v1",
                "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
                "proof": "none",
                "compact": true
            }
        }),
    );
    assert!(!is_error, "v2 edit failed: {edited}");
    assert_eq!(edited["project"]["current_revision"]["number"], 2);
    assert_eq!(edited["project"]["version_count"], 2);
    let status = loop {
        let (is_error, status, _) =
            client.tool("job_status", json!({"job_id": job_id}));
        assert!(!is_error, "job_status failed: {status}");
        if matches!(
            status["state"].as_str(),
            Some("completed" | "failed" | "cancelled")
        ) {
            break status;
        }
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(status["state"], "completed", "v1 job failed: {status}");
    let exported = &status["result"]["result"];
    assert_eq!(exported["version"]["id"], v1_id);
    assert_eq!(exported["version"]["number"], 1);
    assert_eq!(exported["relative_path"], "cutline-exports/cutline-v1.srt");
    let default_srt = workspace.join("cutline-exports/cutline-v1.srt");
    let default_text = fs::read_to_string(&default_srt).expect("read default v1 srt");
    assert!(default_text.contains(&v1_caption));
    assert_no_temp_entries(&workspace, "after queued v1 export");

    let (manifest_v2, manifest_v2_value) = read_manifest(&data, &project_id);
    assert_eq!(manifest_counts(&manifest_v2_value), (1, 2, Some(2)));
    let v1_preview = fs::read(preview_path(&data, &project_id, &v1_id)).expect("v1 preview");

    // Export all three formats from v1 while current is v2.
    let srt = expect_export_ok(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some("固定 v1/字幕.srt"),
        None,
    );
    let fcpxml = expect_export_ok(
        &mut client,
        &workspace,
        "fcpxml",
        Some("v1"),
        Some("固定 v1/时间线.fcpxml"),
        None,
    );
    let mp4 = expect_export_ok(
        &mut client,
        &workspace,
        "mp4",
        Some("v1"),
        Some("固定 v1/成片.mp4"),
        None,
    );
    for (label, payload) in [("srt", &srt), ("fcpxml", &fcpxml), ("mp4", &mp4)] {
        assert_eq!(payload["result"]["version"]["id"], v1_id, "{label}");
        assert_eq!(payload["result"]["version"]["number"], 1, "{label}");
    }
    assert!(
        fs::read_to_string(workspace.join("固定 v1/字幕.srt"))
            .unwrap()
            .contains(&v1_caption)
    );
    let xml = fs::read_to_string(workspace.join("固定 v1/时间线.fcpxml")).unwrap();
    assert!(xml.contains(&v1_caption));
    validate_fcpxml_export_text(&xml).expect("v1 FCPXML valid");
    let mp4_path = workspace.join("固定 v1/成片.mp4");
    assert_eq!(probe_video_frames(&mp4_path), 50);
    decode_video_file(&mp4_path);
    assert_eq!(fs::read(&mp4_path).unwrap(), v1_preview);
    assert_eq!(mp4["result"]["source"]["revision_id"], v1_id);
    assert_eq!(mp4["result"]["source"]["revision_number"], 1);
    assert_eq!(read_manifest(&data, &project_id).0, manifest_v2);
    assert_eq!(manifest_counts(&json_from_bytes(&manifest_v2)), (1, 2, Some(2)));
    assert_no_temp_entries(&workspace, "after fixed v1 exports");

    let finished = client.finish();
    finished.assert_clean_success();
}

// ---------------------------------------------------------------------------
// 6. MP4 only copies a Playable trusted fixed preview; non-playable/symlink
//    states reject without creating the default export directory, while pure
//    project exports still succeed without touching previews
// ---------------------------------------------------------------------------

#[test]
fn mp4_export_requires_playable_trusted_preview_and_pure_exports_do_not_touch_worker() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("tempdir");
        let seeded = seed_v1(temp.path(), "工作区 F MP4 #1 100%", "data F-preview");
        let SeededV1 {
            mut client,
            workspace,
            data,
            project_id,
            revision_id: v1_id,
            v1_caption,
            ..
        } = seeded;
        let preview = preview_path(&data, &project_id, &v1_id);
        let preview_bytes = fs::read(&preview).expect("preview bytes");
        let (manifest_before, _) = read_manifest(&data, &project_id);
        let preview_len = probe_video_frames(&preview);
        assert_eq!(preview_len, 50);
        let forbidden_paths = vec![
            ("data root", canonical_string(&data)),
            ("project dir", canonical_string(&project_dir(&data, &project_id))),
            ("workspace root", canonical_string(&workspace)),
            ("preview path", canonical_string(&preview)),
        ];

        // Normal MP4 export: byte-identical copy, correct source label, no new
        // version and no preview bytes change.
        let mp4 = expect_export_ok(
            &mut client,
            &workspace,
            "mp4",
            Some("v1"),
            Some("来源 标注/成片 #1.mp4"),
            None,
        );
        let exported = workspace.join("来源 标注/成片 #1.mp4");
        assert_eq!(fs::read(&exported).unwrap(), preview_bytes);
        assert_eq!(mp4["result"]["version"]["id"], v1_id);
        assert_eq!(mp4["result"]["source"]["kind"], "preview_copy");
        assert_eq!(mp4["result"]["source"]["revision_id"], v1_id);
        assert_eq!(mp4["result"]["source"]["preview_state"], "playable");
        assert_eq!(mp4["result"]["source"]["reencoded"], false);
        assert_eq!(mp4["result"]["source"]["new_version"], false);
        assert_eq!(read_manifest(&data, &project_id).0, manifest_before);
        assert_eq!(fs::read(&preview).unwrap(), preview_bytes);
        let finished = client.finish();
        finished.assert_clean_success();
        let ledger_before_failed = fs::read(export_ledger_path(&data, &project_id))
            .expect("ledger exists after normal export");

        // Mark persisted preview state failed while the old preview file stays
        // on disk. MP4 export to default path must reject before creating
        // cutline-exports (B03 observation); SRT/FCPXML still export and must
        // not trigger preview recovery/worker or modify manifest/preview.
        let failed_manifest =
            set_preview_state_in_manifest(&data, &project_id, &v1_id, "failed");
        let tree_before_failed = snapshot_tree(&workspace);
        let mut client = StdioClient::spawn(&data, &[]);
        client.initialize();
        let reopened = open_project(&mut client, &workspace);
        assert_eq!(reopened["project"]["id"], project_id);
        assert!(
            !workspace.join("cutline-exports").exists(),
            "test setup expects no default export directory yet"
        );
        let (failed, failed_response) = expect_export_error_response(
            &mut client,
            &workspace,
            "mp4",
            Some("v1"),
            None,
            None,
            "preview_failed",
        );
        assert_eq!(failed["ok"], false);
        assert_eq!(
            failed["error"]["details"]["preview_path"],
            json!(format!("revisions/{v1_id}/preview.mp4"))
        );
        assert_response_has_no_abs_paths(&failed_response, &forbidden_paths, "failed MP4 export");
        assert!(
            !workspace.join("cutline-exports").exists(),
            "rejected MP4 export must not create cutline-exports: {}",
            tree_diff(&tree_before_failed, &snapshot_tree(&workspace))
        );
        assert_tree_unchanged(
            &tree_before_failed,
            &snapshot_tree(&workspace),
            "failed-state rejected MP4",
        );
        assert_eq!(read_manifest(&data, &project_id).0, failed_manifest);
        assert_eq!(
            fs::read(export_ledger_path(&data, &project_id)).unwrap(),
            ledger_before_failed,
            "rejected failed-state export must not modify export ledger"
        );
        assert_eq!(fs::read(&preview).unwrap(), preview_bytes);

        // Pure project exports work under non-playable preview state and do
        // not touch preview bytes, manifest or preview_tasks.
        let srt = expect_export_ok(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some("纯工程 导出/字幕.srt"),
            None,
        );
        assert_eq!(srt["result"]["version"]["number"], 1);
        assert!(
            fs::read_to_string(workspace.join("纯工程 导出/字幕.srt"))
                .unwrap()
                .contains(&v1_caption)
        );
        let fcpxml = expect_export_ok(
            &mut client,
            &workspace,
            "fcpxml",
            Some("v1"),
            Some("纯工程 导出/时间线.fcpxml"),
            None,
        );
        assert_eq!(fcpxml["result"]["version"]["number"], 1);
        validate_fcpxml_export_text(
            &fs::read_to_string(workspace.join("纯工程 导出/时间线.fcpxml")).unwrap(),
        )
        .expect("pure FCPXML valid");
        assert_eq!(read_manifest(&data, &project_id).0, failed_manifest);
        assert_eq!(fs::read(&preview).unwrap(), preview_bytes);
        let finished = client.finish();
        finished.assert_clean_success();
        let ledger_before_saved = fs::read(export_ledger_path(&data, &project_id)).unwrap();

        // Saved state (no error) also blocks MP4 as preview_unavailable and
        // creates no output directory.
        let saved_manifest = set_preview_state_in_manifest(&data, &project_id, &v1_id, "saved");
        let mut client = StdioClient::spawn(&data, &[]);
        client.initialize();
        open_project(&mut client, &workspace);
        let tree_before_saved = snapshot_tree(&workspace);
        let (saved, saved_response) = expect_export_error_response(
            &mut client,
            &workspace,
            "mp4",
            Some("v1"),
            Some("已保存 拒绝/成片.mp4"),
            None,
            "preview_unavailable",
        );
        assert_eq!(
            saved["error"]["details"]["preview_path"],
            json!(format!("revisions/{v1_id}/preview.mp4"))
        );
        assert_response_has_no_abs_paths(&saved_response, &forbidden_paths, "saved MP4 export");
        assert!(!workspace.join("已保存 拒绝").exists());
        assert_tree_unchanged(
            &tree_before_saved,
            &snapshot_tree(&workspace),
            "saved-state rejected MP4",
        );
        assert_eq!(read_manifest(&data, &project_id).0, saved_manifest);
        assert_eq!(
            fs::read(export_ledger_path(&data, &project_id)).unwrap(),
            ledger_before_saved,
            "rejected saved-state export must not modify export ledger"
        );
        let finished = client.finish();
        finished.assert_clean_success();

        // Symlink leaf preview: even with Playable persisted state, MP4 export
        // rejects as untrusted preview_failed, creates no directory and never
        // copies external content.
        let external = temp.path().join("外部 视频 #1.mp4");
        fs::write(&external, b"EXTERNAL-VIDEO-BYTES-B04-DO-NOT-COPY").unwrap();
        let backup = preview.with_extension("mp4.bak");
        fs::rename(&preview, &backup).unwrap();
        symlink(&external, &preview).unwrap();
        let playable_manifest =
            set_preview_state_in_manifest(&data, &project_id, &v1_id, "playable");
        let mut client = StdioClient::spawn(&data, &[]);
        client.initialize();
        open_project(&mut client, &workspace);
        let tree_before_link = snapshot_tree(&workspace);
        let ledger_before_link = fs::read(export_ledger_path(&data, &project_id)).unwrap();
        // Preview query and retry errors for the untrusted leaf must also redact
        // absolute host/data/project paths.
        let preview_query = client.tool_response(
            "project_task",
            json!({
                "folder": folder_arg(&workspace),
                "action": "preview",
                "input": {"version": "v1"}
            }),
        );
        let query_result = &preview_query["result"];
        assert_eq!(query_result["isError"], true);
        let query_payload: Value = serde_json::from_str(
            query_result["content"][0]["text"].as_str().expect("query text"),
        )
        .expect("query payload");
        assert_eq!(query_payload["error"]["details"]["preview_path"], json!(format!("revisions/{v1_id}/preview.mp4")));
        assert_response_has_no_abs_paths(&preview_query, &forbidden_paths, "untrusted preview query");
        let preview_retry = client.tool_response(
            "project_task",
            json!({
                "folder": folder_arg(&workspace),
                "action": "preview",
                "input": {"version": "v1", "retry": true}
            }),
        );
        let retry_result = &preview_retry["result"];
        assert_eq!(retry_result["isError"], true);
        let retry_payload: Value = serde_json::from_str(
            retry_result["content"][0]["text"].as_str().expect("retry text"),
        )
        .expect("retry payload");
        assert_eq!(retry_payload["error"]["details"]["preview_path"], json!(format!("revisions/{v1_id}/preview.mp4")));
        assert_response_has_no_abs_paths(&preview_retry, &forbidden_paths, "untrusted preview retry");

        let (link_export, link_response) = expect_export_error_response(
            &mut client,
            &workspace,
            "mp4",
            Some("v1"),
            Some("链接 拒绝/成片.mp4"),
            None,
            "preview_failed",
        );
        assert_eq!(
            link_export["error"]["details"]["preview_path"],
            json!(format!("revisions/{v1_id}/preview.mp4"))
        );
        assert_response_has_no_abs_paths(&link_response, &forbidden_paths, "untrusted MP4 export");
        assert!(!workspace.join("链接 拒绝").exists());
        assert_tree_unchanged(
            &tree_before_link,
            &snapshot_tree(&workspace),
            "symlink-state rejected MP4",
        );
        assert_eq!(read_manifest(&data, &project_id).0, playable_manifest);
        assert_eq!(
            fs::read(export_ledger_path(&data, &project_id)).unwrap(),
            ledger_before_link,
            "untrusted preview error must not modify export ledger"
        );
        let finished = client.finish();
        finished.assert_clean_success();
        fs::remove_file(&preview).unwrap();
        fs::rename(&backup, &preview).unwrap();
    }
}

// ---------------------------------------------------------------------------
// 6b. Strict known-export ledger: unrecorded/modified targets are refused,
//     recorded overwrite is allowed and stored outside workspace/manifest
// ---------------------------------------------------------------------------

#[test]
fn export_ledger_strict_whitelist_tracks_digest_and_rejects_modified_or_unbound_files() {
    let temp = tempfile::tempdir().expect("tempdir");
    let seeded = seed_v1(temp.path(), "工作区 G 账本 #1 100%", "data G-ledger");
    let SeededV1 {
        mut client,
        workspace,
        data,
        project_id,
        workspace_clip,
        v1_caption,
        ..
    } = seeded;
    let (manifest_v1, manifest_value) = read_manifest(&data, &project_id);
    assert_eq!(manifest_counts(&manifest_value), (1, 1, Some(1)));
    let clip_bytes = fs::read(&workspace_clip).unwrap();
    let ledger_path = export_ledger_path(&data, &project_id);
    assert!(!ledger_path.exists(), "ledger must not exist before any export");

    // Reviewer counterexample A: hand-written ordinary .srt must not be
    // overwritable even with overwrite=true.
    let user_note = workspace.join("用户 笔记 #1.srt");
    let user_note_bytes = b"USER-NOT-AN-EXPORT-SRT-SENTINEL-B04-R2\n".to_vec();
    fs::write(&user_note, &user_note_bytes).unwrap();

    // Reviewer counterexample B: an unbound user video freshly placed in the
    // workspace after binding must not be overwritten as if it were an export.
    let unbound_dir = workspace.join("新 素材");
    fs::create_dir_all(&unbound_dir).unwrap();
    let unbound_video = unbound_dir.join("未绑定 用户 视频 #1.mp4");
    make_clip(&unbound_video);
    let unbound_bytes = fs::read(&unbound_video).unwrap();

    let before_rejections = snapshot_tree(&workspace);
    expect_export_error(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some("用户 笔记 #1.srt"),
        Some(true),
        "unauthorized_path",
    );
    assert_eq!(fs::read(&user_note).unwrap(), user_note_bytes);
    assert_tree_unchanged(
        &before_rejections,
        &snapshot_tree(&workspace),
        "unrecorded ordinary srt overwrite",
    );
    assert_eq!(read_manifest(&data, &project_id).0, manifest_v1);
    assert!(!ledger_path.exists(), "rejection must not create ledger");

    let before_unbound = snapshot_tree(&workspace);
    expect_export_error(
        &mut client,
        &workspace,
        "mp4",
        Some("v1"),
        Some("新 素材/未绑定 用户 视频 #1.mp4"),
        Some(true),
        "unauthorized_path",
    );
    assert_eq!(fs::read(&unbound_video).unwrap(), unbound_bytes);
    assert_tree_unchanged(
        &before_unbound,
        &snapshot_tree(&workspace),
        "unbound user mp4 overwrite",
    );
    assert_eq!(read_manifest(&data, &project_id).0, manifest_v1);
    assert!(!ledger_path.exists());
    assert_no_ledger_temp(&project_dir(&data, &project_id), "after ledger rejections");

    // First successful export records the fixed-version identity/digest in the
    // independent project-data ledger, not in project.json or workspace.
    let recorded_first = "已知 导出 #1.srt";
    let first = expect_export_ok(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(recorded_first),
        None,
    );
    assert_eq!(first["result"]["version"]["number"], 1);
    let recorded_target = workspace.join(recorded_first);
    let first_bytes = fs::read(&recorded_target).unwrap();
    assert!(String::from_utf8_lossy(&first_bytes).contains(&v1_caption));
    assert_eq!(read_manifest(&data, &project_id).0, manifest_v1);
    assert!(!workspace.join("export_ledger.json").exists());
    assert!(ledger_path.is_file());
    let ledger_value = read_export_ledger_file(&data, &project_id);
    let entries = ledger_value["entries"].as_array().expect("ledger entries");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["relative_path"], recorded_first);
    assert_eq!(entries[0]["format"], "srt");
    assert_eq!(entries[0]["bytes"], first_bytes.len() as u64);
    assert_eq!(entries[0]["sha256"], sha256_hex(&first_bytes));
    assert_eq!(entries[0]["source"]["kind"], "revision_export");
    assert_eq!(entries[0]["source"]["revision_number"], 1);
    assert_no_ledger_temp(&project_dir(&data, &project_id), "after first export");

    // Default conflict on recorded target remains output_exists and leaves
    // ledger/target bytes intact.
    let ledger_after_first = fs::read(&ledger_path).unwrap();
    let before_conflict = snapshot_tree(&workspace);
    expect_export_error(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(recorded_first),
        None,
        "output_exists",
    );
    assert_tree_unchanged(
        &before_conflict,
        &snapshot_tree(&workspace),
        "recorded export default conflict",
    );
    assert_eq!(fs::read(&ledger_path).unwrap(), ledger_after_first);

    // An authorized export that later acquires a hard-link alias must
    // remain untouched even if its bytes still match the ledger.
    let alias = workspace.join("字幕硬链接.srt");
    fs::hard_link(&recorded_target, &alias).unwrap();
    expect_export_error(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(recorded_first),
        Some(true),
        "unauthorized_path",
    );
    assert_eq!(fs::read(&alias).unwrap(), first_bytes);
    assert_eq!(fs::read(&recorded_target).unwrap(), first_bytes);
    assert_eq!(fs::read(&ledger_path).unwrap(), ledger_after_first);
    fs::remove_file(alias).unwrap();

    // Re-export same fixed content via explicit overwrite succeeds.
    let overwritten_same = expect_export_ok(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(recorded_first),
        Some(true),
    );
    assert_eq!(overwritten_same["result"]["version"]["number"], 1);
    assert_eq!(fs::read(&recorded_target).unwrap(), first_bytes);
    assert_tree_unchanged(
        &before_conflict,
        &snapshot_tree(&workspace),
        "recorded identical overwrite",
    );
    assert_eq!(read_manifest(&data, &project_id).0, manifest_v1);

    // Create v2 with an extra caption and overwrite a second recorded export
    // with genuinely changed bytes; only that target may change.
    let recorded_second = "已知 导出 二 #1.srt";
    expect_export_ok(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(recorded_second),
        None,
    );
    let second_target = workspace.join(recorded_second);
    let second_v1_bytes = fs::read(&second_target).unwrap();
    let (is_error, v2, _) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "apply_edit",
            "input": {
                "expected_revision": "v1",
                "caption_ops": [
                    {"op": "add", "start_frame": 30, "end_frame": 40, "text": "第二版 账本 覆盖 #1"}
                ],
                "proof": "none",
                "compact": true
            }
        }),
    );
    assert!(!is_error, "v2 edit failed: {v2}");
    assert_eq!(v2["project"]["current_revision"]["number"], 2);
    let (manifest_v2, manifest_v2_value) = read_manifest(&data, &project_id);
    assert_eq!(manifest_counts(&manifest_v2_value), (1, 2, Some(2)));
    let before_overwrite_v2 = snapshot_tree(&workspace);
    let overwritten_v2 = expect_export_ok(
        &mut client,
        &workspace,
        "srt",
        Some("v2"),
        Some(recorded_second),
        Some(true),
    );
    assert_eq!(overwritten_v2["result"]["version"]["number"], 2);
    let second_v2_bytes = fs::read(&second_target).unwrap();
    assert_ne!(second_v2_bytes, second_v1_bytes);
    assert!(String::from_utf8_lossy(&second_v2_bytes).contains("第二版 账本 覆盖 #1"));
    let diff: Vec<String> = tree_diff(&before_overwrite_v2, &snapshot_tree(&workspace))
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(diff.len(), 1, "only recorded target may change: {diff:?}");
    assert!(
        diff[0].contains(&format!("~ {recorded_second}:")),
        "unexpected overwrite diff: {diff:?}"
    );
    assert_eq!(read_manifest(&data, &project_id).0, manifest_v2);
    assert_eq!(fs::read(&workspace_clip).unwrap(), clip_bytes);
    assert_eq!(fs::read(&unbound_video).unwrap(), unbound_bytes);
    let ledger_v2 = read_export_ledger_file(&data, &project_id);
    let entries = ledger_v2["entries"].as_array().expect("ledger entries");
    assert_eq!(entries.len(), 2, "ledger keeps one entry per relative path");
    let updated = entries
        .iter()
        .find(|entry| entry["relative_path"] == recorded_second)
        .expect("updated ledger entry");
    assert_eq!(updated["format"], "srt");
    assert_eq!(updated["bytes"], second_v2_bytes.len() as u64);
    assert_eq!(updated["sha256"], sha256_hex(&second_v2_bytes));
    assert_eq!(updated["source"]["kind"], "revision_export");
    assert_eq!(updated["source"]["revision_number"], 2);
    assert_no_ledger_temp(&project_dir(&data, &project_id), "after v2 overwrite");

    // User modifies a recorded export out-of-band: overwrite must reject,
    // preserve sentinel bytes and leave ledger unchanged.
    let modified_sentinel = b"USER-MODIFIED-RECORDED-EXPORT-B04-R2\n".to_vec();
    fs::write(&recorded_target, &modified_sentinel).unwrap();
    let ledger_before_modified = fs::read(&ledger_path).unwrap();
    let before_modified_attempt = snapshot_tree(&workspace);
    expect_export_error(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(recorded_first),
        Some(true),
        "unauthorized_path",
    );
    assert_eq!(fs::read(&recorded_target).unwrap(), modified_sentinel);
    assert_tree_unchanged(
        &before_modified_attempt,
        &snapshot_tree(&workspace),
        "modified recorded export overwrite",
    );
    assert_eq!(read_manifest(&data, &project_id).0, manifest_v2);
    assert_eq!(fs::read(&ledger_path).unwrap(), ledger_before_modified);
    assert_no_temp_entries(&workspace, "after ledger safety checks");

    let finished = client.finish();
    finished.assert_clean_success();
}

#[test]
fn export_ledger_corrupt_or_malformed_is_structured_and_preserves_original() {
    let temp = tempfile::tempdir().expect("tempdir");
    let seeded = seed_v1(temp.path(), "工作区 H 账本损坏 #1 100%", "data H-corrupt");
    let SeededV1 {
        mut client,
        workspace,
        data,
        project_id,
        ..
    } = seeded;
    let recorded = "已记录 导出 #1.srt";
    expect_export_ok(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(recorded),
        None,
    );
    let target = workspace.join(recorded);
    let target_bytes = fs::read(&target).unwrap();
    let finished = client.finish();
    finished.assert_clean_success();
    let ledger_path = export_ledger_path(&data, &project_id);
    assert!(ledger_path.is_file());
    let (manifest_bytes, _) = read_manifest(&data, &project_id);
    let workspace_path = canonical_string(&workspace);
    let data_path = canonical_string(&data);
    let project_path = canonical_string(&project_dir(&data, &project_id));
    let forbidden = vec![
        ("workspace path", workspace_path),
        ("data path", data_path),
        ("project dir", project_path),
    ];

    // 1. Malformed JSON ledger.
    let corrupt = b"{ this is not a valid export ledger".to_vec();
    fs::write(&ledger_path, &corrupt).unwrap();
    let tree_before = snapshot_tree(&workspace);
    let mut client = StdioClient::spawn(&data, &[]);
    client.initialize();
    open_project(&mut client, &workspace);
    let (is_error, payload, response) = export_call(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some("损坏 新目录/新.srt"),
        None,
    );
    assert!(is_error, "corrupt ledger export must fail: {payload}");
    assert_eq!(payload["error"]["code"], "corrupt_ledger");
    assert_response_has_no_abs_paths(&response, &forbidden, "corrupt ledger new export");
    assert!(!workspace.join("损坏 新目录").exists());
    assert_tree_unchanged(&tree_before, &snapshot_tree(&workspace), "corrupt ledger new export");
    assert_eq!(read_manifest(&data, &project_id).0, manifest_bytes);
    assert_eq!(fs::read(&ledger_path).unwrap(), corrupt, "corrupt ledger must be preserved untouched");
    assert_no_ledger_temp(&project_dir(&data, &project_id), "after corrupt ledger rejection");
    // Overwriting a previously recorded path also fails closed on corrupt ledger.
    let (is_error, overwrite_payload, _) = export_call(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(recorded),
        Some(true),
    );
    assert!(is_error, "corrupt ledger overwrite must fail: {overwrite_payload}");
    assert_eq!(overwrite_payload["error"]["code"], "corrupt_ledger");
    assert_eq!(fs::read(&target).unwrap(), target_bytes);
    assert_tree_unchanged(&tree_before, &snapshot_tree(&workspace), "corrupt ledger overwrite");
    assert_eq!(fs::read(&ledger_path).unwrap(), corrupt);
    let finished = client.finish();
    finished.assert_clean_success();

    // 2. Valid JSON with malformed schema (path traversal + invalid digest).
    let malformed = serde_json::to_vec(&json!({
        "version": 1,
        "entries": [{
            "relative_path": "../越界.srt",
            "format": "srt",
            "source": {},
            "bytes": 1,
            "sha256": "not-a-digest"
        }]
    }))
    .unwrap();
    fs::write(&ledger_path, &malformed).unwrap();
    let mut client = StdioClient::spawn(&data, &[]);
    client.initialize();
    open_project(&mut client, &workspace);
    let (is_error, payload, response) = export_call(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some("损坏 新目录 二/新.srt"),
        None,
    );
    assert!(is_error, "malformed ledger export must fail: {payload}");
    assert_eq!(payload["error"]["code"], "corrupt_ledger");
    assert_response_has_no_abs_paths(&response, &forbidden, "malformed ledger export");
    assert!(!workspace.join("损坏 新目录 二").exists());
    assert_tree_unchanged(&tree_before, &snapshot_tree(&workspace), "malformed ledger export");
    assert_eq!(fs::read(&ledger_path).unwrap(), malformed);
    assert_no_ledger_temp(&project_dir(&data, &project_id), "after malformed ledger rejection");
    let finished = client.finish();
    finished.assert_clean_success();
}

#[test]
fn export_ledger_concurrent_and_repeated_exports_remain_consistent() {
    let temp = tempfile::tempdir().expect("tempdir");
    let seeded = seed_v1(temp.path(), "工作区 I 并发账本 #1 100%", "data I-concurrent");
    let SeededV1 {
        mut client,
        workspace,
        data,
        project_id,
        v1_caption,
        ..
    } = seeded;
    let (manifest_v1, _) = read_manifest(&data, &project_id);
    let folder = folder_arg(&workspace);
    let paths = ["并发 导出/一.srt", "并发 导出/二.srt"];
    let id_one = client.next_id;
    let id_two = client.next_id + 1;
    client.next_id += 2;
    let request_one = json!({
        "jsonrpc": "2.0",
        "id": id_one,
        "method": "tools/call",
        "params": {
            "name": "project_task",
            "arguments": {
                "folder": folder,
                "action": "export",
                "input": {"format": "srt", "version": "v1", "path": paths[0]}
            }
        }
    });
    let request_two = json!({
        "jsonrpc": "2.0",
        "id": id_two,
        "method": "tools/call",
        "params": {
            "name": "project_task",
            "arguments": {
                "folder": folder,
                "action": "export",
                "input": {"format": "srt", "version": "v1", "path": paths[1]}
            }
        }
    });
    client.send_value(&request_one);
    client.send_value(&request_two);
    let mut seen_ids = BTreeSet::new();
    for _ in 0..2 {
        let line = client.recv_line();
        let response: Value = serde_json::from_str(&line).expect("concurrent response JSON");
        let id = response["id"].as_u64().expect("response id");
        seen_ids.insert(id);
        let result = &response["result"];
        assert_eq!(result["isError"], false, "concurrent export failed: {response}");
        let payload: Value = serde_json::from_str(
            result["content"][0]["text"].as_str().expect("concurrent payload text"),
        )
        .expect("concurrent payload JSON");
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["result"]["version"]["number"], 1);
    }
    assert_eq!(seen_ids, BTreeSet::from([id_one, id_two]));

    for relative in paths {
        let path = workspace.join(relative);
        let text = fs::read_to_string(&path).expect("read concurrent export");
        assert!(text.contains(&v1_caption));
    }
    assert_eq!(read_manifest(&data, &project_id).0, manifest_v1);
    let ledger_path = export_ledger_path(&data, &project_id);
    let ledger_bytes = fs::read(&ledger_path).expect("read concurrent ledger");
    let ledger: Value = serde_json::from_slice(&ledger_bytes).unwrap();
    let entries = ledger["entries"].as_array().expect("ledger entries");
    assert_eq!(entries.len(), 2);
    for relative in paths {
        let target = workspace.join(relative);
        let bytes = fs::read(&target).unwrap();
        let entry = entries
            .iter()
            .find(|entry| entry["relative_path"] == relative)
            .expect("ledger entry for concurrent export");
        assert_eq!(entry["bytes"], bytes.len() as u64);
        assert_eq!(entry["sha256"], sha256_hex(&bytes));
    }
    assert_no_ledger_temp(&project_dir(&data, &project_id), "after concurrent exports");

    // Repeated export to same path stays conflict-only; explicit overwrite
    // updates the same ledger entry without duplicating it.
    expect_export_error(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(paths[0]),
        None,
        "output_exists",
    );
    assert_eq!(fs::read(&ledger_path).unwrap(), ledger_bytes);
    expect_export_ok(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(paths[0]),
        Some(true),
    );
    let ledger_after = read_export_ledger_file(&data, &project_id);
    assert_eq!(ledger_after["entries"].as_array().unwrap().len(), 2);
    assert_no_ledger_temp(&project_dir(&data, &project_id), "after repeated overwrite");
    assert_eq!(read_manifest(&data, &project_id).0, manifest_v1);
    assert_no_temp_entries(&workspace, "after concurrent exports");
    let finished = client.finish();
    finished.assert_clean_success();
}

// ---------------------------------------------------------------------------
// 6c. Post-commit preview failure error redaction (preview_failed_error)
// ---------------------------------------------------------------------------

#[test]
fn preview_failed_error_redacts_absolute_data_project_and_preview_paths() {
    let temp = tempfile::tempdir().expect("tempdir");
    let seeded = seed_v1(temp.path(), "工作区 J 预览脱敏 #1 100%", "data J-preview-redact");
    let SeededV1 {
        mut client,
        workspace,
        data,
        project_id,
        ..
    } = seeded;
    let (_, manifest) = read_manifest(&data, &project_id);
    let asset_id = manifest["assets"][0]["id"].as_str().expect("asset id").to_string();
    let extension = manifest["assets"][0]["extension"]
        .as_str()
        .expect("asset extension")
        .to_string();
    let source_media = project_dir(&data, &project_id)
        .join("media")
        .join(format!("{asset_id}.{extension}"));
    assert!(source_media.is_file(), "project source media must exist");
    fs::remove_file(&source_media).expect("remove source media to force preview failure");
    let workspace_root = canonical_string(&workspace);
    let data_root = canonical_string(&data);
    let project_root = canonical_string(&project_dir(&data, &project_id));

    let (is_error, failure, response) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "apply_edit",
            "input": {
                "expected_revision": "v1",
                "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}],
                "proof": "changed",
                "compact": true
            }
        }),
    );
    assert!(is_error, "preview failure must return business error: {failure}");
    assert_eq!(failure["error"]["code"], "preview_failed");
    assert_eq!(failure["commit"]["committed"], true);
    assert!(failure.get("data_dir").is_none(), "error envelope must not expose data_dir: {failure}");
    assert!(
        failure["project"].get("workspace_dir").is_none(),
        "error project summary must not expose workspace_dir: {failure}"
    );
    let v2_id = failure["commit"]["revision_id"].as_str().expect("v2 revision id");
    let forbidden = vec![
        ("data root", data_root),
        ("project dir", project_root.clone()),
        ("workspace root", workspace_root),
        (
            "v2 preview path",
            format!("{project_root}/revisions/{v2_id}/preview.mp4"),
        ),
        ("revision dir", format!("{project_root}/revisions/{v2_id}")),
    ];
    assert_response_has_no_abs_paths(&response, &forbidden, "post-commit preview failure");
    assert_response_has_no_abs_paths(&failure, &forbidden, "post-commit preview failure payload");
    let finished = client.finish();
    finished.assert_clean_success();
}

// ---------------------------------------------------------------------------
// 6d. Recursive error redaction with separate workspace/data ancestors and
//     malformed persisted preview_error text
// ---------------------------------------------------------------------------

#[test]
fn preview_errors_redact_recursive_absolute_paths_secrets_and_success_paths_stay_intact() {
    let workspace_base = tempfile::tempdir().expect("workspace base");
    let data_base = tempfile::tempdir().expect("data base");
    let workspace = workspace_base.path().join("工作区 红 脱敏 #1 100%");
    fs::create_dir_all(&workspace).expect("workspace");
    let data = data_base.path().join("data 红");
    let source = workspace_base.path().join("源 视频 #1 100%.mp4");
    make_clip(&source);
    let mut client = StdioClient::spawn(&data, &[]);
    client.initialize();
    let opened = open_project(&mut client, &workspace);
    let project_id = opened["project"]["id"].as_str().expect("project id").to_string();
    let clip_dir = workspace.join("素材 目录 #1 100%");
    fs::create_dir_all(&clip_dir).expect("clip dir");
    let clip = clip_dir.join("clip 素材 #1 100%.mp4");
    fs::copy(&source, &clip).expect("copy clip");
    import_relative(
        &mut client,
        &workspace,
        "素材 目录 #1 100%/clip 素材 #1 100%.mp4",
        "脱敏 素材 #1",
    );
    let edited = apply_v1(&mut client, &workspace, "脱敏 第一句 #1 100%");
    let v1_id = edited["project"]["current_revision"]["id"]
        .as_str()
        .expect("v1 id")
        .to_string();
    // Successful preview query keeps the documented absolute video_path.
    let (is_error, preview_ok, _) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "preview",
            "input": {"version": "v1"}
        }),
    );
    assert!(!is_error, "successful preview query failed: {preview_ok}");
    let video_path = PathBuf::from(
        preview_ok["result"]["video_path"]
            .as_str()
            .expect("successful preview video_path"),
    );
    assert!(video_path.is_absolute());
    assert!(video_path.is_file());
    let finished = client.finish();
    finished.assert_clean_success();

    let workspace_abs = canonical_string(&workspace);
    let data_abs = canonical_string(&data);
    let project_abs = canonical_string(&project_dir(&data, &project_id));
    let preview_abs = canonical_string(&preview_path(&data, &project_id, &v1_id));
    let secret = "SECRET_TOKEN_R3_PROBE_9a4f";
    let internal_token = "b04-internal-token-r3-7c2e";
    let injected = format!(
        "worker failed at {workspace_abs}/素材 目录 #1 100%/clip 素材 #1 100%.mp4; other /etc/passwd; win C:\\Users\\secret\\clip.mp4; unc \\\\server\\share\\secret.txt; url https://alice:pa55word@example.test/private; token {secret}; internal {internal_token}"
    );
    let manifest_path = manifest_path(&data, &project_id);
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["previews"][&v1_id] = json!({
        "state": "failed",
        "error": {"code": "render_failed", "message": injected}
    });
    let malicious_manifest = serde_json::to_vec(&manifest).unwrap();
    fs::write(&manifest_path, &malicious_manifest).unwrap();

    let forbidden = vec![
        ("workspace absolute", workspace_abs.clone()),
        ("data absolute", data_abs.clone()),
        ("project absolute", project_abs.clone()),
        ("preview absolute", preview_abs.clone()),
        ("unix etc path", "/etc/passwd".to_string()),
        ("windows user path", "C:\\Users\\secret".to_string()),
        ("unc share path", "\\\\server\\share".to_string()),
        ("url credentials", "alice:pa55word".to_string()),
        ("injected secret", secret.to_string()),
        ("internal token", internal_token.to_string()),
    ];
    let workspace_before = snapshot_tree(&workspace);
    let ledger_path = export_ledger_path(&data, &project_id);
    assert!(!ledger_path.exists());

    let mut client = StdioClient::spawn(&data, &[]);
    client.initialize();
    open_project(&mut client, &workspace);

    // 1. Preview query error.
    let query_response = client.tool_response(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "preview",
            "input": {"version": "v1"}
        }),
    );
    assert_eq!(query_response["result"]["isError"], true);
    let query_payload: Value = serde_json::from_str(
        query_response["result"]["content"][0]["text"]
            .as_str()
            .expect("query text"),
    )
    .unwrap();
    assert_eq!(query_payload["error"]["code"], "preview_failed");
    assert_eq!(
        query_payload["error"]["details"]["preview_path"],
        json!(format!("revisions/{v1_id}/preview.mp4"))
    );
    assert_response_has_no_abs_paths(&query_response, &forbidden, "recursive preview query");
    let query_message = query_payload["error"]["details"]["preview_error"]["message"]
        .as_str()
        .expect("query preview_error.message");
    assert_eq!(
        query_message, "预览渲染失败",
        "persisted preview_error text must be replaced by the fixed safe message"
    );
    for (name, needle) in &forbidden {
        assert!(
            !query_message.contains(needle),
            "parsed preview_error.message leaked {name}: {query_message}"
        );
    }

    // 2. MP4 export error.
    let export_response = {
        let (is_error, payload, response) = export_call(
            &mut client,
            &workspace,
            "mp4",
            Some("v1"),
            None,
            None,
        );
        assert!(is_error, "failed preview MP4 export must fail: {payload}");
        assert_eq!(payload["error"]["code"], "preview_failed");
        assert_eq!(
            payload["error"]["details"]["preview_path"],
            json!(format!("revisions/{v1_id}/preview.mp4"))
        );
        let export_message = payload["error"]["details"]["preview_error"]["message"]
            .as_str()
            .expect("export preview_error.message");
        for (name, needle) in &forbidden {
            assert!(
                !export_message.contains(needle),
                "parsed export preview_error.message leaked {name}: {export_message}"
            );
        }
        assert_response_has_no_abs_paths(&response, &forbidden, "recursive MP4 export");
        response
    };
    let _ = export_response;
    assert!(!workspace.join("cutline-exports").exists());
    assert_tree_unchanged(
        &workspace_before,
        &snapshot_tree(&workspace),
        "redacted failed preview rejections",
    );
    assert_eq!(fs::read(&manifest_path).unwrap(), malicious_manifest);
    assert!(!ledger_path.exists());

    // 3. Preview retry error through preview_retry_worker_error (untrusted
    //    preview leaf; no worker write). The response remains recursively
    //    redacted and keeps relative preview_path.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let preview = preview_path(&data, &project_id, &v1_id);
        let backup = preview.with_extension("mp4.redact-backup");
        fs::rename(&preview, &backup).unwrap();
        let external = workspace_base.path().join("外部 目标 #1 100%.mp4");
        fs::write(&external, b"EXTERNAL-REDACTION-TARGET").unwrap();
        symlink(&external, &preview).unwrap();
        let retry_response = client.tool_response(
            "project_task",
            json!({
                "folder": folder_arg(&workspace),
                "action": "preview",
                "input": {"version": "v1", "retry": true}
            }),
        );
        assert_eq!(retry_response["result"]["isError"], true);
        let retry_payload: Value = serde_json::from_str(
            retry_response["result"]["content"][0]["text"]
                .as_str()
                .expect("retry text"),
        )
        .unwrap();
        assert_eq!(retry_payload["error"]["code"], "preview_failed");
        assert_eq!(
            retry_payload["error"]["details"]["preview_path"],
            json!(format!("revisions/{v1_id}/preview.mp4"))
        );
        assert_response_has_no_abs_paths(&retry_response, &forbidden, "recursive preview retry");
        fs::remove_file(&preview).unwrap();
        fs::rename(&backup, &preview).unwrap();
    }
    let finished = client.finish();
    finished.assert_clean_success();
}

// ---------------------------------------------------------------------------
// 6e. Unix literal backslash paths are rejected; reported relative paths,
//     actual files and ledger keys stay identical for path variants
// ---------------------------------------------------------------------------

#[test]
fn platform_separators_and_adjacent_or_variant_paths_keep_distinct_ledger_keys() {
    let temp = tempfile::tempdir().expect("tempdir");
    let seeded = seed_v1(temp.path(), "工作区 K 路径键 #1 100%", "data K-paths");
    let SeededV1 {
        mut client,
        workspace,
        data,
        project_id,
        v1_caption,
        ..
    } = seeded;
    let ledger_path = export_ledger_path(&data, &project_id);
    let before_backslash = snapshot_tree(&workspace);

    #[cfg(not(windows))]
    let rejected_paths = [
        "反斜杠\\字幕.srt",
        "反斜杠\\子目录\\字幕.srt",
        "反斜杠\\\\连续\\字幕.srt",
        "末尾反斜杠\\",
        "混合\\汉字 文件\\字幕.srt",
    ];
    #[cfg(windows)]
    let rejected_paths = [
        r"..\outside.srt",
        r"C:\outside.srt",
        r"反斜杠\字幕.srt:stream",
        "尾随 空格 文件.srt ",
        "尾随 点 文件.srt.",
    ];
    for variant in rejected_paths {
        for format in ["srt", "package"] {
            expect_export_error(
                &mut client,
                &workspace,
                format,
                Some("v1"),
                Some(variant),
                None,
                "unauthorized_path",
            );
        }
        #[cfg(not(windows))]
        assert!(!workspace.join(variant).exists(), "unexpected file: {variant}");
    }
    assert_tree_unchanged(
        &before_backslash,
        &snapshot_tree(&workspace),
        "rejected export paths",
    );
    assert!(!ledger_path.exists(), "rejected paths must not record ledger");

    // Both platforms report and record the actual path with forward slashes.
    let forward_relative = "反斜杠/字幕.srt";
    let exported = expect_export_ok(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(if cfg!(windows) { r"反斜杠\字幕.srt" } else { forward_relative }),
        None,
    );
    assert_eq!(exported["result"]["relative_path"], forward_relative);
    let forward_path = workspace.join(forward_relative);
    assert!(forward_path.is_file());
    assert!(fs::read_to_string(&forward_path).unwrap().contains(&v1_caption));
    let ledger = read_export_ledger_file(&data, &project_id);
    let paths: Vec<&str> = ledger["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["relative_path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&forward_relative));
    assert!(paths.iter().all(|path| !path.contains('\\')));
    assert!(workspace.join(paths[0]).is_file());

    // Copy to an unrecorded nested path with the same content: overwrite must
    // reject and preserve bytes, because only the exact path is recorded.
    let copied = workspace.join("反斜杠/副本 字幕.srt");
    fs::copy(&forward_path, &copied).unwrap();
    let copied_before = fs::read(&copied).unwrap();
    expect_export_error(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some("反斜杠/副本 字幕.srt"),
        Some(true),
        "unauthorized_path",
    );
    assert_eq!(fs::read(&copied).unwrap(), copied_before);

    // Dot segments and duplicate forward separators normalize consistently to
    // the same actual path/key; response relative_path names that exact file.
    let dotted_input = "./点段 目录/./子 #1 100%//字幕 #1.srt";
    let dotted_relative = "点段 目录/子 #1 100%/字幕 #1.srt";
    let dotted = expect_export_ok(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(dotted_input),
        None,
    );
    assert_eq!(dotted["result"]["relative_path"], dotted_relative);
    assert!(workspace.join(dotted_relative).is_file());
    expect_export_error(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(dotted_relative),
        None,
        "output_exists",
    );
    let ledger = read_export_ledger_file(&data, &project_id);
    let dotted_entry = ledger["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["relative_path"] == dotted_relative)
        .expect("normalized dotted ledger key");
    assert_eq!(
        dotted_entry["relative_path"],
        dotted_relative,
        "ledger keys never retain ./ or // components"
    );
    expect_export_ok(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some("./点段 目录/子 #1 100%/字幕 #1.srt"),
        Some(true),
    );

    // Adjacent copy, case variant and rename are distinct paths and do not
    // inherit the recorded export authorization.
    let original_relative = "相邻 目录/原 文件.srt";
    expect_export_ok(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(original_relative),
        None,
    );
    let original_path = workspace.join(original_relative);
    let original_bytes = fs::read(&original_path).unwrap();
    for (variant, label) in [
        ("相邻 目录/复制 文件.srt", "copy"),
        ("相邻 目录/原 文件.SRT", "case"),
    ] {
        let variant_path = workspace.join(variant);
        fs::create_dir_all(variant_path.parent().unwrap()).unwrap();
        fs::write(&variant_path, &original_bytes).unwrap();
        let before = fs::read(&variant_path).unwrap();
        expect_export_error(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some(variant),
            Some(true),
            "unauthorized_path",
        );
        assert_eq!(fs::read(&variant_path).unwrap(), before, "{label}");
    }
    let renamed = workspace.join("相邻 目录/改名 文件.srt");
    fs::rename(&original_path, &renamed).unwrap();
    let renamed_before = fs::read(&renamed).unwrap();
    expect_export_error(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some("相邻 目录/改名 文件.srt"),
        Some(true),
        "unauthorized_path",
    );
    assert_eq!(fs::read(&renamed).unwrap(), renamed_before);

    // Trailing space/dot names remain exact distinct keys; the same exact
    // recorded path can be overwritten but a trimmed adjacent path cannot.
    #[cfg(not(windows))]
    for (trailing, trimmed) in [
        ("尾随 空格 文件.srt ", "尾随 空格 文件.srt"),
        ("尾随 点 文件.srt.", "尾随 点 文件.srt"),
    ] {
        let exported = expect_export_ok(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some(trailing),
            None,
        );
        assert_eq!(exported["result"]["relative_path"], trailing);
        assert!(workspace.join(trailing).is_file());
        expect_export_ok(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some(trailing),
            Some(true),
        );
        let trimmed_path = workspace.join(trimmed);
        fs::copy(workspace.join(trailing), &trimmed_path).unwrap();
        let trimmed_before = fs::read(&trimmed_path).unwrap();
        expect_export_error(
            &mut client,
            &workspace,
            "srt",
            Some("v1"),
            Some(trimmed),
            Some(true),
            "unauthorized_path",
        );
        assert_eq!(fs::read(&trimmed_path).unwrap(), trimmed_before);
    }

    // Unicode NFC vs NFD spellings are distinct files/keys on this platform.
    let nfc = "caf\u{00e9} 文件.srt";
    let nfd = "cafe\u{0301} 文件.srt";
    expect_export_ok(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(nfc),
        None,
    );
    let nfc_bytes = fs::read(workspace.join(nfc)).unwrap();
    fs::write(workspace.join(nfd), &nfc_bytes).unwrap();
    expect_export_error(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(nfd),
        Some(true),
        "unauthorized_path",
    );
    assert_eq!(fs::read(workspace.join(nfd)).unwrap(), nfc_bytes);
    let ledger = read_export_ledger_file(&data, &project_id);
    let entries = ledger["entries"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .all(|entry| entry["relative_path"] != nfd),
        "NFD copy must not be recorded as NFC export"
    );
    assert_eq!(ledger["version"], 2);
    assert_eq!(ledger["project_id"], project_id);
    assert_no_ledger_temp(&project_dir(&data, &project_id), "after path key tests");
    assert_no_temp_entries(&workspace, "after path key tests");
    let finished = client.finish();
    finished.assert_clean_success();
}

// ---------------------------------------------------------------------------
// 6f. Ledger hardening: project/source-schema/revision binding and cross-
//     project copy rejection (local data-dir write trust boundary documented)
// ---------------------------------------------------------------------------

#[test]
fn export_ledger_binds_project_and_source_schema_and_rejects_forged_entries() {
    let temp = tempfile::tempdir().expect("tempdir");
    let seeded = seed_v1(temp.path(), "工作区 L 账本绑定 #1 100%", "data L-bind");
    let SeededV1 {
        mut client,
        workspace,
        data,
        project_id,
        v1_caption: _,
        revision_id: v1_id,
        ..
    } = seeded;
    let recorded = "合法 导出 #1.srt";
    expect_export_ok(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(recorded),
        None,
    );
    let target = workspace.join(recorded);
    let recorded_bytes = fs::read(&target).unwrap();
    let ledger_path = export_ledger_path(&data, &project_id);
    let valid_ledger_bytes = fs::read(&ledger_path).unwrap();
    let ledger: Value = serde_json::from_slice(&valid_ledger_bytes).unwrap();
    assert_eq!(ledger["version"], 2);
    assert_eq!(ledger["project_id"], project_id);
    assert_eq!(ledger["entries"][0]["source"]["kind"], "revision_export");
    assert_eq!(ledger["entries"][0]["source"]["format"], "srt");
    assert_eq!(ledger["entries"][0]["source"]["revision_id"], v1_id);
    assert_eq!(ledger["entries"][0]["source"]["revision_number"], 1);

    // Forged entry with empty source object and matching bytes/digest must
    // make the ledger malformed fail-closed; target/ledger bytes preserved.
    let forged_target = workspace.join("伪造 记录 #1.srt");
    let forged_bytes = b"FORGED-LEDGER-USER-FILE-SENTINEL-R3\n".repeat(2600);
    fs::write(&forged_target, &forged_bytes).unwrap();
    let mut forged_ledger = ledger.clone();
    forged_ledger["entries"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "relative_path": "伪造 记录 #1.srt",
            "format": "srt",
            "source": {},
            "bytes": forged_bytes.len(),
            "sha256": sha256_hex(&forged_bytes),
        }));
    let forged_ledger_bytes = serde_json::to_vec(&forged_ledger).unwrap();
    fs::write(&ledger_path, &forged_ledger_bytes).unwrap();
    let tree_before_forge = snapshot_tree(&workspace);
    let (manifest_before, _) = read_manifest(&data, &project_id);
    expect_export_error(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some("伪造 记录 #1.srt"),
        Some(true),
        "corrupt_ledger",
    );
    assert_eq!(fs::read(&forged_target).unwrap(), forged_bytes);
    assert_eq!(fs::read(&ledger_path).unwrap(), forged_ledger_bytes);
    assert_tree_unchanged(
        &tree_before_forge,
        &snapshot_tree(&workspace),
        "forged ledger source schema",
    );
    assert_eq!(read_manifest(&data, &project_id).0, manifest_before);

    // Structurally valid source pointing at a non-existent revision binding is
    // also rejected as corrupt ledger before touching the target.
    let mut bad_binding = ledger.clone();
    bad_binding["entries"][0]["source"]["revision_number"] = json!(99);
    let bad_binding_bytes = serde_json::to_vec(&bad_binding).unwrap();
    fs::write(&ledger_path, &bad_binding_bytes).unwrap();
    expect_export_error(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(recorded),
        Some(true),
        "corrupt_ledger",
    );
    assert_eq!(fs::read(&target).unwrap(), recorded_bytes);
    assert_eq!(fs::read(&ledger_path).unwrap(), bad_binding_bytes);
    assert_tree_unchanged(
        &tree_before_forge,
        &snapshot_tree(&workspace),
        "invalid revision binding ledger",
    );
    assert_eq!(read_manifest(&data, &project_id).0, manifest_before);

    // Restore the valid ledger and finish first project.
    fs::write(&ledger_path, &valid_ledger_bytes).unwrap();
    expect_export_ok(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some(recorded),
        Some(true),
    );
    let finished = client.finish();
    finished.assert_clean_success();

    // Copying project 1's valid ledger to project 2 (even with matching target
    // bytes) fails project binding validation and preserves both files.
    let second = seed_v1(temp.path(), "工作区 L 账本二 #1 100%", "data L-bind-two");
    let SeededV1 {
        client: mut client2,
        workspace: workspace2,
        data: data2,
        project_id: project2_id,
        ..
    } = second;
    let copied_target = workspace2.join(recorded);
    fs::write(&copied_target, &recorded_bytes).unwrap();
    let copied_target_before = fs::read(&copied_target).unwrap();
    let ledger2_path = export_ledger_path(&data2, &project2_id);
    fs::create_dir_all(ledger2_path.parent().unwrap()).unwrap();
    fs::write(&ledger2_path, &valid_ledger_bytes).unwrap();
    let tree2_before = snapshot_tree(&workspace2);
    expect_export_error(
        &mut client2,
        &workspace2,
        "srt",
        Some("v1"),
        Some(recorded),
        Some(true),
        "corrupt_ledger",
    );
    assert_eq!(fs::read(&copied_target).unwrap(), copied_target_before);
    assert_eq!(fs::read(&ledger2_path).unwrap(), valid_ledger_bytes);
    assert_tree_unchanged(
        &tree2_before,
        &snapshot_tree(&workspace2),
        "cross-project copied ledger",
    );
    let finished2 = client2.finish();
    finished2.assert_clean_success();
}

// ---------------------------------------------------------------------------
// 6g. R3 redaction omissions: backtick/Chinese-adjacent paths, Windows rooted
//     backslash, unencoded '@' in URL passwords, API-key headers, env tokens,
//     query secrets and long random tokens across query/retry/export/proof/job
// ---------------------------------------------------------------------------

#[test]
fn preview_error_redaction_covers_r3_path_token_credential_forms_across_all_error_paths() {
    let workspace_base = tempfile::tempdir().expect("workspace base");
    let data_base = tempfile::tempdir().expect("data base");
    let workspace = workspace_base.path().join("脱敏 工作区 R4 #1 100%");
    fs::create_dir_all(&workspace).expect("workspace");
    let data = data_base.path().join("data R4");
    let source = workspace_base.path().join("源 R4 视频 #1 100%.mp4");
    make_clip(&source);
    let env_secret = "r4-9f2a-7b3c-6d1e-8a4f";
    let env_extra = [("CUTLINE_INTERNAL_TOKEN", env_secret)];
    let mut client = StdioClient::spawn(&data, &env_extra);
    client.initialize();
    let opened = open_project(&mut client, &workspace);
    let project_id = opened["project"]["id"].as_str().expect("project id").to_string();
    let clip_dir = workspace.join("素材 R4");
    fs::create_dir_all(&clip_dir).expect("clip dir");
    fs::copy(&source, clip_dir.join("clip.mp4")).expect("copy clip");
    import_relative(&mut client, &workspace, "素材 R4/clip.mp4", "脱敏 R4 素材");
    let edit_input = json!({
        "project_id": project_id,
        "request_id": "r4-redact-proof-job",
        "expected_revision": null,
        "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 50}],
        "captions": [
            {"start_frame": 0, "end_frame": 25, "text": "脱敏 R4 第一句"},
            {"start_frame": 25, "end_frame": 50, "text": "脱敏 R4 第二句"}
        ],
        "proof": "changed",
        "compact": true
    });
    let (is_error, edited, _) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "apply_edit",
            "input": edit_input
        }),
    );
    assert!(!is_error, "initial apply_edit failed: {edited}");
    let v1_id = edited["commit"]["revision_id"]
        .as_str()
        .expect("v1 id")
        .to_string();
    let (is_error, preview_ok, _) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "preview",
            "input": {"version": "v1"}
        }),
    );
    assert!(!is_error, "successful preview query failed: {preview_ok}");
    let video_path = PathBuf::from(
        preview_ok["result"]["video_path"]
            .as_str()
            .expect("video_path"),
    );
    assert!(video_path.is_absolute() && video_path.is_file());
    let finished = client.finish();
    finished.assert_clean_success();

    let unix_backtick = "/etc/passwd";
    let unix_chinese = "/opt/r4data/file.txt";
    let windows_chinese = r"C:\Users\alice\clip.mp4";
    let rooted_backslash = r"\Users\bob\clip.mp4";
    let credential_url = "https://user:p@55word@cred-host-r4.example.test/private";
    let normal_url = "https://public.example.test/safe/path";
    let query_url = "https://public.example.test/safe/path?token=querysecret-r4-9f2a";
    let api_key = "a1b2c3d4e5f6";
    let bearer_value = "r4bearervalue0123456789";
    let cookie_value = "cookie-session-r4-xyz";
    let internal_token = "0123456789abcdef0123456789abcdef";
    let control_secret = "CONTROL_SECRET_R4_9a4f";
    let injected = format!(
        "backtick `{unix_backtick}`；中文紧邻{unix_chinese}；中文紧邻{windows_chinese}；rooted {rooted_backslash}；url {credential_url}；query {query_url}；X-Api-Key: {api_key}；Proxy-Authorization: Bearer {bearer_value}；Cookie: sid={cookie_value}；CUTLINE_INTERNAL_TOKEN: {internal_token}；env {env_secret}；token {control_secret}；normal 文本 第 1 帧 123；keep {normal_url}"
    );
    let manifest_path = manifest_path(&data, &project_id);
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["previews"][&v1_id] = json!({
        "state": "failed",
        "error": {"code": "render_failed", "message": injected}
    });
    let malicious_manifest = serde_json::to_vec(&manifest).unwrap();
    fs::write(&manifest_path, &malicious_manifest).unwrap();

    let markers: Vec<(&str, String)> = vec![
        ("backtick Unix path", unix_backtick.to_string()),
        ("Chinese-adjacent Unix path", unix_chinese.to_string()),
        ("Chinese-adjacent Windows path", windows_chinese.to_string()),
        ("Windows rooted backslash path", rooted_backslash.to_string()),
        ("URL userinfo", "user:p@55word".to_string()),
        ("URL password residue", "55word".to_string()),
        ("URL credentialed host", "cred-host-r4.example.test".to_string()),
        ("X-Api-Key value", api_key.to_string()),
        ("Bearer value", bearer_value.to_string()),
        ("Cookie value", cookie_value.to_string()),
        ("CUTLINE_INTERNAL_TOKEN value", internal_token.to_string()),
        ("env token value", env_secret.to_string()),
        ("token label value", control_secret.to_string()),
        ("query token value", "querysecret-r4-9f2a".to_string()),
    ];
    let workspace_before = snapshot_tree(&workspace);
    let ledger_path = export_ledger_path(&data, &project_id);
    assert!(!ledger_path.exists());

    let mut client = StdioClient::spawn(&data, &env_extra);
    client.initialize();
    open_project(&mut client, &workspace);

    let check_no_markers = |response: &Value, payload: &Value, label: &str| {
        assert_json_no_text_markers(payload, &markers, label);
        assert_json_no_text_markers(response, &markers, label);
        let text = response.to_string();
        for (name, needle) in &markers {
            assert!(
                !text.contains(needle),
                "{label}: serialized response leaked {name} ({needle:?})"
            );
        }
    };

    // 1. Preview query error retains relative preview_path/retry fields and
    //    normal benign text/URL while stripping all sensitive forms.
    let query_response = client.tool_response(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "preview",
            "input": {"version": "v1"}
        }),
    );
    let query_result = &query_response["result"];
    assert_eq!(query_result["isError"], true);
    let query_payload: Value = serde_json::from_str(
        query_result["content"][0]["text"].as_str().expect("query text"),
    )
    .unwrap();
    assert_eq!(query_payload["error"]["code"], "preview_failed");
    assert_eq!(
        query_payload["error"]["details"]["preview_path"],
        json!(format!("revisions/{v1_id}/preview.mp4"))
    );
    assert_eq!(query_payload["error"]["details"]["retry"]["input"]["retry"], true);
    let query_message = query_payload["error"]["details"]["preview_error"]["message"]
        .as_str()
        .expect("query preview message");
    assert_eq!(query_message, "预览渲染失败");
    check_no_markers(&query_response, &query_payload, "r3-shaped preview query");
    // Normal fixed Chinese error message for a non-preview error is preserved
    // and carries no raw revision input.
    let (is_error, bad_version, _) = export_call(
        &mut client,
        &workspace,
        "srt",
        Some("正常错误检查/../../../v999"),
        Some("正常 检查 #1.srt"),
        None,
    );
    assert!(is_error);
    assert_eq!(bad_version["error"]["code"], "revision_not_found");
    assert_eq!(bad_version["error"]["message"], "无法定位指定版本");

    // 2. MP4 export error.
    let (is_error, export_payload, export_response) =
        export_call(&mut client, &workspace, "mp4", Some("v1"), None, None);
    assert!(is_error, "failed preview MP4 export must fail");
    assert_eq!(export_payload["error"]["code"], "preview_failed");
    assert_eq!(
        export_payload["error"]["details"]["preview_path"],
        json!(format!("revisions/{v1_id}/preview.mp4"))
    );
    check_no_markers(&export_response, &export_payload, "r3-shaped MP4 export");
    assert!(!workspace.join("cutline-exports").exists());

    // 3. Proof replay error path (preview_failed_error includes commit/project/
    //    images_omitted extras).
    let (is_error, proof_payload, proof_response) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "apply_edit",
            "input": edit_input.clone()
        }),
    );
    assert!(is_error, "failed preview proof replay must be a business error");
    assert_eq!(proof_payload["error"]["code"], "preview_failed");
    assert_eq!(proof_payload["commit"]["committed"], true);
    assert_eq!(proof_payload["commit"]["revision_id"], v1_id);
    check_no_markers(&proof_response, &proof_payload, "r3-shaped proof replay");

    // 4. Async job error details preserving commit credential.
    let (is_error, job_submit, _) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "apply_edit",
            "job": true,
            "input": edit_input.clone()
        }),
    );
    assert!(!is_error, "job proof replay submission failed: {job_submit}");
    let job_id = job_submit["job_id"].as_str().expect("job id").to_string();
    let status = loop {
        let (is_error, status, response) = client.tool("job_status", json!({"job_id": job_id}));
        assert!(!is_error, "job_status failed: {status}");
        if matches!(
            status["state"].as_str(),
            Some("completed" | "failed" | "cancelled")
        ) {
            check_no_markers(&response, &status, "r3-shaped async proof job");
            break status;
        }
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status["state"], "completed", "preview-failed replay job: {status}");
    assert_eq!(status["result"]["ok"], false);
    assert_eq!(status["result"]["error"]["code"], "preview_failed");
    assert_eq!(status["result"]["commit"]["revision_id"], v1_id);

    // 5. Async MP4 export job error (no commit extra).
    let (is_error, export_job, _) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "export",
            "job": true,
            "input": {"format": "mp4", "version": "v1"}
        }),
    );
    assert!(!is_error, "export job submission failed: {export_job}");
    let export_job_id = export_job["job_id"].as_str().expect("export job id").to_string();
    let export_status = loop {
        let (is_error, status, response) =
            client.tool("job_status", json!({"job_id": export_job_id}));
        assert!(!is_error, "export job_status failed: {status}");
        if matches!(
            status["state"].as_str(),
            Some("completed" | "failed" | "cancelled")
        ) {
            check_no_markers(&response, &status, "r3-shaped async export job");
            break status;
        }
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(export_status["state"], "failed", "failed-preview export job: {export_status}");
    assert_eq!(export_status["error"]["code"], "preview_failed");
    assert!(!workspace.join("cutline-exports").exists());
    assert_eq!(fs::read(&manifest_path).unwrap(), malicious_manifest);
    assert_tree_unchanged(
        &workspace_before,
        &snapshot_tree(&workspace),
        "r3 redaction query/export/proof/job rejections",
    );
    assert!(!ledger_path.exists());

    // 6. Preview retry error (untrusted preview leaf) keeps relative
    //    preview_path and leaks nothing.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let preview = preview_path(&data, &project_id, &v1_id);
        let backup = preview.with_extension("mp4.r4-backup");
        fs::rename(&preview, &backup).unwrap();
        let external = workspace_base.path().join("外部 R4 目标.mp4");
        fs::write(&external, b"EXTERNAL-R4-TARGET").unwrap();
        symlink(&external, &preview).unwrap();
        let retry_response = client.tool_response(
            "project_task",
            json!({
                "folder": folder_arg(&workspace),
                "action": "preview",
                "input": {"version": "v1", "retry": true}
            }),
        );
        assert_eq!(retry_response["result"]["isError"], true);
        let retry_payload: Value = serde_json::from_str(
            retry_response["result"]["content"][0]["text"]
                .as_str()
                .expect("retry text"),
        )
        .unwrap();
        assert_eq!(retry_payload["error"]["code"], "preview_failed");
        assert_eq!(
            retry_payload["error"]["details"]["preview_path"],
            json!(format!("revisions/{v1_id}/preview.mp4"))
        );
        check_no_markers(&retry_response, &retry_payload, "r3-shaped preview retry");
        fs::remove_file(&preview).unwrap();
        fs::rename(&backup, &preview).unwrap();
    }
    let finished = client.finish();
    finished.assert_clean_success();
}

// ---------------------------------------------------------------------------
// 6h. Structural fixed-template error output plus adversarial R4 forms:
//     paths with spaces/Chinese comma, IPv6 credentialed URL, multi-cookie
//     headers, JSON/escaped JSON short secrets, broad CUTLINE_* env values
// ---------------------------------------------------------------------------

#[test]
fn preview_error_output_is_fixed_template_for_r4_adversarial_paths_cookies_json_and_env() {
    let workspace_base = tempfile::tempdir().expect("workspace base");
    let data_base = tempfile::tempdir().expect("data base");
    let workspace = workspace_base.path().join("工作区 空格 路径 #1 100%");
    fs::create_dir_all(&workspace).expect("workspace");
    let data = data_base.path().join("data 空格 目录");
    let source = workspace_base.path().join("源 空格 视频 #1 100%.mp4");
    make_clip(&source);
    let env_secret = "r5-env-secret-7c3a";
    let env_password = "r5envpassword9f2a";
    let env_extra = [
        ("CUTLINE_R5_CUSTOM_SECRET", env_secret),
        ("CUTLINE_R5_LOGIN_PASSWORD", env_password),
    ];
    let mut client = StdioClient::spawn(&data, &env_extra);
    client.initialize();
    let opened = open_project(&mut client, &workspace);
    let project_id = opened["project"]["id"].as_str().expect("project id").to_string();
    let clip_rel = "素材 目录 #1 100%/clip 素材 #1 100%.mp4";
    fs::create_dir_all(workspace.join("素材 目录 #1 100%")).expect("clip dir");
    fs::copy(&source, workspace.join(clip_rel)).expect("copy clip");
    import_relative(&mut client, &workspace, clip_rel, "素材 空格 #1");
    let edit_input = json!({
        "project_id": project_id,
        "request_id": "r5-redact-proof-job",
        "expected_revision": null,
        "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 50}],
        "captions": [{"start_frame": 0, "end_frame": 25, "text": "第一句 空格"}],
        "proof": "changed",
        "compact": true
    });
    let (is_error, edited, _) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "apply_edit",
            "input": edit_input
        }),
    );
    assert!(!is_error, "initial apply_edit failed: {edited}");
    let v1_id = edited["commit"]["revision_id"]
        .as_str()
        .expect("v1 id")
        .to_string();
    let (is_error, preview_ok, _) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "preview",
            "input": {"version": "v1"}
        }),
    );
    assert!(!is_error, "successful preview query failed: {preview_ok}");
    let video_path = PathBuf::from(
        preview_ok["result"]["video_path"]
            .as_str()
            .expect("success video_path"),
    );
    assert!(video_path.is_absolute() && video_path.is_file());
    let finished = client.finish();
    finished.assert_clean_success();

    let workspace_abs = canonical_string(&workspace);
    let injected = format!(
        "A {workspace_abs}/素材 目录 #1 100%/clip 素材 #1 100%.mp4; B /home/alice/客户 名单/报告.txt; C C:\\Users\\Alice Smith\\My Report.txt; D /home/alice/项目，报告.txt; E https://user:pa55word@[2001:db8::1]:8443/private/data; Cookie: sid=abc123def456; session=ghijkl7890; Set-Cookie: a=111222333; b=444555666; F {{\"password\":\"abc123\",\"token\":\"xyz789\"}}; G {{\\\"password\\\":\\\"qqq111\\\"}}; H 中文\\\\server\\share\\file.txt; I 中文\\Users\\bob\\file.txt; Proxy-Authorization: Basic dXNlcjpwYXNz; token CONTROL_SECRET_R4_9a4f; env {env_secret} {env_password}; J https://public.example.test/safe/path"
    );
    let manifest_path = manifest_path(&data, &project_id);
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["previews"][&v1_id] = json!({
        "state": "failed",
        "error": {"code": "render_failed", "message": injected}
    });
    let malicious_manifest = serde_json::to_vec(&manifest).unwrap();
    fs::write(&manifest_path, &malicious_manifest).unwrap();

    let markers: Vec<(&str, String)> = vec![
        ("workspace path", workspace_abs.clone()),
        ("workspace tail", "空格 路径 #1 100%".to_string()),
        ("unix spaced path", "/home/alice/客户 名单/报告.txt".to_string()),
        ("unix spaced tail", "名单".to_string()),
        ("windows spaced path", "C:\\Users\\Alice Smith\\My Report.txt".to_string()),
        ("windows spaced tail", "Smith\\My Report.txt".to_string()),
        ("chinese comma path", "/home/alice/项目，报告.txt".to_string()),
        ("chinese comma tail", "，报告.txt".to_string()),
        ("ipv6 userinfo", "user:pa55word".to_string()),
        ("ipv6 password", "pa55word".to_string()),
        ("ipv6 host port", "2001:db8::1".to_string()),
        ("ipv6 remainder", "]:8443/private/data".to_string()),
        ("cookie later", "ghijkl7890".to_string()),
        ("set-cookie later", "444555666".to_string()),
        ("plain json password", "abc123".to_string()),
        ("plain json token", "xyz789".to_string()),
        ("escaped json password", "qqq111".to_string()),
        ("unc path", "\\\\server\\share\\file.txt".to_string()),
        ("rooted path", "\\Users\\bob\\file.txt".to_string()),
        ("basic credential", "dXNlcjpwYXNz".to_string()),
        ("control secret", "CONTROL_SECRET_R4_9a4f".to_string()),
        ("env custom secret", env_secret.to_string()),
        ("env custom password", env_password.to_string()),
    ];
    let workspace_before = snapshot_tree(&workspace);
    let ledger_path = export_ledger_path(&data, &project_id);
    assert!(!ledger_path.exists());

    let mut client = StdioClient::spawn(&data, &env_extra);
    client.initialize();
    open_project(&mut client, &workspace);
    let check_no_markers = |response: &Value, payload: &Value, label: &str| {
        assert_json_no_text_markers(payload, &markers, label);
        assert_json_no_text_markers(response, &markers, label);
        let text = response.to_string();
        for (name, needle) in &markers {
            assert!(
                !text.contains(needle),
                "{label}: serialized response leaked {name} ({needle:?})"
            );
        }
    };

    // preview query
    let query_response = client.tool_response(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "preview",
            "input": {"version": "v1"}
        }),
    );
    assert_eq!(query_response["result"]["isError"], true);
    let query_payload: Value = serde_json::from_str(
        query_response["result"]["content"][0]["text"]
            .as_str()
            .expect("query text"),
    )
    .unwrap();
    assert_eq!(query_payload["error"]["code"], "preview_failed");
    assert_eq!(
        query_payload["error"]["details"]["preview_path"],
        json!(format!("revisions/{v1_id}/preview.mp4"))
    );
    assert_eq!(
        query_payload["error"]["details"]["preview_error"]["message"],
        json!("预览渲染失败")
    );
    assert_eq!(query_payload["error"]["details"]["retry"]["input"]["retry"], true);
    check_no_markers(&query_response, &query_payload, "r4-adversarial preview query");

    // MP4 export
    let (is_error, export_payload, export_response) =
        export_call(&mut client, &workspace, "mp4", Some("v1"), None, None);
    assert!(is_error);
    assert_eq!(export_payload["error"]["code"], "preview_failed");
    assert_eq!(
        export_payload["error"]["details"]["preview_path"],
        json!(format!("revisions/{v1_id}/preview.mp4"))
    );
    check_no_markers(&export_response, &export_payload, "r4-adversarial MP4 export");
    assert!(!workspace.join("cutline-exports").exists());

    // proof replay error
    let (is_error, proof_payload, proof_response) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "apply_edit",
            "input": edit_input.clone()
        }),
    );
    assert!(is_error);
    assert_eq!(proof_payload["error"]["code"], "preview_failed");
    assert_eq!(proof_payload["commit"]["revision_id"], v1_id);
    check_no_markers(&proof_response, &proof_payload, "r4-adversarial proof replay");

    // apply_edit job (completed error envelope preserving commit)
    let (is_error, job_submit, _) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "apply_edit",
            "job": true,
            "input": edit_input.clone()
        }),
    );
    assert!(!is_error, "job submission failed: {job_submit}");
    let job_id = job_submit["job_id"].as_str().expect("job id").to_string();
    let status = loop {
        let (is_error, status, response) = client.tool("job_status", json!({"job_id": job_id}));
        assert!(!is_error);
        if matches!(status["state"].as_str(), Some("completed" | "failed" | "cancelled")) {
            check_no_markers(&response, &status, "r4-adversarial apply_edit job");
            break status;
        }
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status["state"], "completed");
    assert_eq!(status["result"]["ok"], false);
    assert_eq!(status["result"]["error"]["code"], "preview_failed");
    assert_eq!(status["result"]["commit"]["revision_id"], v1_id);

    // export job (failed with safe message only)
    let (is_error, export_job, _) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "export",
            "job": true,
            "input": {"format": "mp4", "version": "v1"}
        }),
    );
    assert!(!is_error);
    let export_job_id = export_job["job_id"].as_str().expect("export job id").to_string();
    let export_status = loop {
        let (is_error, status, response) =
            client.tool("job_status", json!({"job_id": export_job_id}));
        assert!(!is_error);
        if matches!(status["state"].as_str(), Some("completed" | "failed" | "cancelled")) {
            check_no_markers(&response, &status, "r4-adversarial export job");
            break status;
        }
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(export_status["state"], "failed");
    assert_eq!(export_status["error"]["code"], "preview_failed");
    assert!(!workspace.join("cutline-exports").exists());
    assert_eq!(fs::read(&manifest_path).unwrap(), malicious_manifest);
    assert_tree_unchanged(
        &workspace_before,
        &snapshot_tree(&workspace),
        "r4-adversarial query/export/proof/job rejections",
    );
    assert!(!ledger_path.exists());

    // preview retry error (untrusted leaf)
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let preview = preview_path(&data, &project_id, &v1_id);
        let backup = preview.with_extension("mp4.r5-backup");
        fs::rename(&preview, &backup).unwrap();
        let external = workspace_base.path().join("外部 R5 目标.mp4");
        fs::write(&external, b"EXTERNAL-R5-TARGET").unwrap();
        symlink(&external, &preview).unwrap();
        let retry_response = client.tool_response(
            "project_task",
            json!({
                "folder": folder_arg(&workspace),
                "action": "preview",
                "input": {"version": "v1", "retry": true}
            }),
        );
        assert_eq!(retry_response["result"]["isError"], true);
        let retry_payload: Value = serde_json::from_str(
            retry_response["result"]["content"][0]["text"]
                .as_str()
                .expect("retry text"),
        )
        .unwrap();
        assert_eq!(retry_payload["error"]["code"], "preview_failed");
        assert_eq!(
            retry_payload["error"]["details"]["preview_path"],
            json!(format!("revisions/{v1_id}/preview.mp4"))
        );
        check_no_markers(&retry_response, &retry_payload, "r4-adversarial preview retry");
        fs::remove_file(&preview).unwrap();
        fs::rename(&backup, &preview).unwrap();
    }
    let finished = client.finish();
    finished.assert_clean_success();
}

// ---------------------------------------------------------------------------
// 6i. Structural whitelist/audit: persisted preview code whitelist, non-Turn
//     action fixed messages, edit details whitelist, marker matrix across all
//     tool error exits
// ---------------------------------------------------------------------------

#[test]
fn structural_error_templates_whitelist_codes_details_and_no_free_text_markers() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("工作区 R6 结构 #1 100%");
    fs::create_dir_all(&workspace).expect("workspace");
    let data = temp.path().join("data R6");
    let source = temp.path().join("源 R6 视频 #1 100%.mp4");
    make_clip(&source);
    let mut client = StdioClient::spawn(&data, &[]);
    client.initialize();
    let opened = open_project(&mut client, &workspace);
    let project_id = opened["project"]["id"].as_str().expect("project id").to_string();
    let clip_dir = workspace.join("素材 R6");
    fs::create_dir_all(&clip_dir).expect("clip dir");
    fs::copy(&source, clip_dir.join("clip.mp4")).expect("copy clip");
    import_relative(&mut client, &workspace, "素材 R6/clip.mp4", "R6 素材");
    let edit_input = json!({
        "project_id": project_id,
        "request_id": "r6-struct-proof",
        "expected_revision": null,
        "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 50}],
        "captions": [{"start_frame": 0, "end_frame": 25, "text": "第一句"}],
        "proof": "changed",
        "compact": true
    });
    let (is_error, edited, _) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "apply_edit",
            "input": edit_input
        }),
    );
    assert!(!is_error, "initial edit failed: {edited}");
    let v1_id = edited["commit"]["revision_id"]
        .as_str()
        .expect("v1 id")
        .to_string();
    let (is_error, preview_ok, _) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "preview",
            "input": {"version": "v1"}
        }),
    );
    assert!(!is_error, "successful preview query failed: {preview_ok}");
    let video_path = PathBuf::from(preview_ok["result"]["video_path"].as_str().unwrap());
    assert!(video_path.is_absolute() && video_path.is_file());
    let finished = client.finish();
    finished.assert_clean_success();

    let code_marker = "deadbeef0123456789abcdef";
    let msg_marker = "PERSISTED_MESSAGE_MARKER_R6";
    let project_marker = "PROJECT_NAME_MARKER_R6";
    let asset_marker = "ASSET_NAME_MARKER_R6";
    let user_marker = "USER_INPUT_FREE_TEXT_R6_MARKER";
    let provider_marker = "PROVIDER_TEXT_MARKER_R6";
    let ledger_marker = "LEDGER_FIELD_MARKER_R6";
    let folder_marker = "FOLDER_INPUT_MARKER_R6";
    let manifest_path = manifest_path(&data, &project_id);
    let original_manifest: Value =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    let code_variants: Vec<(&str, String, &str, &str)> = vec![
        ("empty", String::new(), "preview_failed", "预览生成失败"),
        ("overlong", "a".repeat(180), "preview_failed", "预览生成失败"),
        ("path", "/etc/passwd".to_string(), "preview_failed", "预览生成失败"),
        ("token-hex", code_marker.to_string(), "preview_failed", "预览生成失败"),
        (
            "control",
            "bad\u{0001}code\u{0007}".to_string(),
            "preview_failed",
            "预览生成失败",
        ),
        ("unknown", "totally_unknown_code".to_string(), "preview_failed", "预览生成失败"),
        ("known-render-failed", "render_failed".to_string(), "render_failed", "预览渲染失败"),
        ("known-preview-render-failed", "preview_render_failed".to_string(), "preview_render_failed", "预览渲染失败"),
        ("known-preview-install-failed", "preview_install_failed".to_string(), "preview_install_failed", "预览安装失败"),
        ("known-preview-output-missing", "preview_output_missing".to_string(), "preview_output_missing", "预览输出缺失"),
        ("known-preview-missing", "preview_missing".to_string(), "preview_missing", "预览文件不存在或不可用"),
        ("known-preview-not-playable", "preview_not_playable".to_string(), "preview_not_playable", "预览状态不可播放"),
        ("known-preview-permission-error", "preview_permission_error".to_string(), "preview_permission_error", "预览文件权限不足或不可访问"),
        ("known-preview-io-error", "preview_io_error".to_string(), "preview_io_error", "预览文件读取失败"),
        ("known-preview-staging-changed", "preview_staging_changed".to_string(), "preview_staging_changed", "预览文件在暂存前发生变化"),
        ("known-preview-worker-terminated", "preview_worker_terminated".to_string(), "preview_worker_terminated", "预览任务已终止"),
        ("known-preview-cancelled", "preview_cancelled".to_string(), "preview_cancelled", "预览生成已取消"),
        ("known-preview-failed", "preview_failed".to_string(), "preview_failed", "预览生成失败"),
        ("known-preview-state-failed", "preview_state_failed".to_string(), "preview_state_failed", "预览状态记录失败"),
        ("known-preview-generator-panicked", "preview_generator_panicked".to_string(), "preview_generator_panicked", "预览生成器异常终止"),
        ("known-untrusted-preview-path", "untrusted_preview_path".to_string(), "untrusted_preview_path", "预览文件不存在或不可用"),
    ];
    for (label, raw_code, expected_code, expected_message) in &code_variants {
        let mut manifest = original_manifest.clone();
        manifest["name"] = json!(project_marker);
        manifest["assets"][0]["name"] = json!(asset_marker);
        manifest["previews"][&v1_id] = json!({
            "state": "failed",
            "error": {"code": raw_code, "message": msg_marker}
        });
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        fs::write(&manifest_path, &manifest_bytes).unwrap();
        let mut client = StdioClient::spawn(&data, &[]);
        client.initialize();
        open_project(&mut client, &workspace);

        let mut markers = vec![
            ("persisted message", msg_marker.to_string()),
            ("project name", project_marker.to_string()),
            ("asset name", asset_marker.to_string()),
        ];
        if !raw_code.is_empty() && raw_code != expected_code {
            markers.push(("raw code", raw_code.clone()));
        }
        let expected_message = *expected_message;
        // preview query
        let (is_error, query_payload, query_response) = client.tool(
            "project_task",
            json!({
                "folder": folder_arg(&workspace),
                "action": "preview",
                "input": {"version": "v1"}
            }),
        );
        assert!(is_error, "preview query {label}: {query_payload}");
        assert_eq!(query_payload["error"]["code"], "preview_failed", "{label}");
        assert_eq!(
            query_payload["error"]["details"]["preview_error"]["code"],
            json!(expected_code),
            "{label}: {query_payload}"
        );
        assert_eq!(
            query_payload["error"]["details"]["preview_error"]["message"],
            json!(expected_message),
            "{label}: {query_payload}"
        );
        assert_eq!(
            query_payload["error"]["details"]["preview_path"],
            json!(format!("revisions/{v1_id}/preview.mp4"))
        );
        assert_json_no_text_markers(&query_response, &markers, &format!("query {label}"));
        // MP4 export
        let (is_error, export_payload, export_response) =
            export_call(&mut client, &workspace, "mp4", Some("v1"), None, None);
        assert!(is_error, "export {label}");
        assert_eq!(export_payload["error"]["code"], "preview_failed");
        assert_eq!(
            export_payload["error"]["details"]["preview_error"]["code"],
            json!(expected_code),
            "{label}: {export_payload}"
        );
        assert_eq!(
            export_payload["error"]["details"]["preview_error"]["message"],
            json!(expected_message)
        );
        assert_json_no_text_markers(&export_response, &markers, &format!("export {label}"));
        // proof replay
        let (is_error, proof_payload, proof_response) = client.tool(
            "project_task",
            json!({
                "folder": folder_arg(&workspace),
                "action": "apply_edit",
                "input": edit_input.clone()
            }),
        );
        assert!(is_error, "proof replay {label}");
        assert_eq!(proof_payload["error"]["code"], "preview_failed");
        assert_eq!(proof_payload["commit"]["committed"], true);
        assert_eq!(proof_payload["commit"]["revision_id"], v1_id);
        assert_eq!(
            proof_payload["commit"]["preview_error"]["code"],
            json!(expected_code),
            "{label}: {proof_payload}"
        );
        assert_eq!(
            proof_payload["commit"]["preview_error"]["message"],
            json!(expected_message)
        );
        assert_eq!(proof_payload["project"]["name"], "项目");
        assert_json_no_text_markers(&proof_response, &markers, &format!("proof {label}"));
        assert!(!workspace.join("cutline-exports").exists());
        assert_eq!(fs::read(&manifest_path).unwrap(), manifest_bytes);
        let finished = client.finish();
        finished.assert_clean_success();
    }

    // Restore known code + persisted message and audit non-Turn actions, edit
    // details whitelist, parameter layer and export_timeline fixed messages.
    let mut manifest = original_manifest.clone();
    manifest["name"] = json!(project_marker);
    manifest["assets"][0]["name"] = json!(asset_marker);
    manifest["previews"][&v1_id] = json!({
        "state": "failed",
        "error": {"code": "render_failed", "message": msg_marker}
    });
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    fs::write(&manifest_path, &manifest_bytes).unwrap();
    let mut client = StdioClient::spawn(&data, &[]);
    client.initialize();
    open_project(&mut client, &workspace);
    let markers = vec![
        ("user input", user_marker.to_string()),
        ("persisted message", msg_marker.to_string()),
        ("project name", project_marker.to_string()),
        ("asset name", asset_marker.to_string()),
        ("code marker", code_marker.to_string()),
        ("provider marker", provider_marker.to_string()),
        ("ledger marker", ledger_marker.to_string()),
        ("folder marker", folder_marker.to_string()),
    ];

    let (is_error, view_payload, view_response) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "view_frames",
            "input": {"target": "source", "id": user_marker, "frames": [0]}
        }),
    );
    assert!(is_error, "view_frames source invalid id must fail");
    assert_eq!(view_payload["error"]["code"], "action_failed");
    assert_eq!(view_payload["error"]["message"], "查看画面失败");
    assert_json_no_text_markers(&view_response, &markers, "view_frames source marker");

    let (is_error, transcribe_payload, transcribe_response) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "transcribe",
            "input": {
                "target": "source",
                "id": user_marker,
                "language": "zh",
                "force": false,
                "words_for": [],
                "compact": true
            }
        }),
    );
    assert!(is_error, "transcribe source invalid id must fail");
    assert_eq!(transcribe_payload["error"]["code"], "action_failed");
    assert_eq!(transcribe_payload["error"]["message"], "语音转写失败");
    assert_json_no_text_markers(&transcribe_response, &markers, "transcribe source marker");

    let (is_error, timeline_frames_payload, timeline_frames_response) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "view_frames",
            "input": {"target": "timeline", "id": user_marker, "frames": [0]}
        }),
    );
    assert!(is_error, "timeline view_frames with bad id must fail");
    assert_eq!(timeline_frames_payload["error"]["code"], "action_failed");
    assert_json_no_text_markers(
        &timeline_frames_response,
        &markers,
        "view_frames timeline marker",
    );

    let (is_error, edit_payload, edit_response) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "apply_edit",
            "input": {
                "project_id": project_id,
                "request_id": user_marker,
                "expected_revision": user_marker,
                "operations": [{"op": "remove_range", "start_frame": 0, "end_frame": 1}],
                "proof": "none",
                "compact": true
            }
        }),
    );
    assert!(is_error, "invalid expected_revision must fail");
    assert_eq!(edit_payload["error"]["code"], "revision_not_found");
    assert_eq!(edit_payload["error"]["message"], "找不到指定版本");
    assert!(
        edit_payload["error"]["details"].get("expected_revision").is_none(),
        "raw expected_revision must not be echoed in details: {edit_payload}"
    );
    assert_eq!(
        edit_payload["error"]["details"]["reason"],
        json!("revision_not_found")
    );
    assert_json_no_text_markers(&edit_response, &markers, "apply_edit details marker");

    // B01 safe UUID details remain available (wrong project id) with no free text.
    let wrong_project = uuid::Uuid::new_v4();
    let (is_error, mismatch_payload, mismatch_response) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "apply_edit",
            "input": {
                "project_id": wrong_project.to_string(),
                "request_id": "r6-safe-wrong-project",
                "expected_revision": "v1",
                "operations": [{"op": "remove_range", "start_frame": 0, "end_frame": 1}],
                "proof": "none",
                "compact": true
            }
        }),
    );
    assert!(is_error);
    assert_eq!(mismatch_payload["error"]["code"], "project_mismatch");
    assert_eq!(
        mismatch_payload["error"]["details"]["expected_project_id"],
        json!(project_id)
    );
    assert_eq!(
        mismatch_payload["error"]["details"]["actual_project_id"],
        json!(wrong_project.to_string())
    );
    assert_json_no_text_markers(&mismatch_response, &markers, "apply_edit mismatch UUID details");

    // Parameter layer / export_timeline / unknown preview version / import path
    // fixed messages do not echo marker text.
    let parameter_cases = vec![
        (
            "unknown tool",
            json!({"name": format!("shell_{user_marker}"), "arguments": {}}),
        ),
        (
            "unknown action",
            json!({
                "name": "project_task",
                "arguments": {"folder": folder_arg(&workspace), "action": format!("act_{user_marker}")}
            }),
        ),
        (
            "unknown field",
            json!({
                "name": "project_task",
                "arguments": {
                    "folder": folder_arg(&workspace),
                    "action": "export",
                    "input": {"format": "srt", format!("__{user_marker}"): 1}
                }
            }),
        ),
        (
            "invalid job id",
            json!({
                "name": "job_status",
                "arguments": {"job_id": user_marker}
            }),
        ),
        (
            "invalid inspect project id",
            json!({
                "name": "inspect_project",
                "arguments": {"folder": folder_arg(&workspace), "project_id": user_marker}
            }),
        ),
    ];
    for (label, params) in parameter_cases {
        let response = client.request("tools/call", params);
        let error = response
            .get("error")
            .unwrap_or_else(|| panic!("{label}: expected JSON-RPC error: {response}"));
        assert_eq!(error["code"], -32602, "{label}: {response}");
        assert_json_no_text_markers(&response, &markers, label);
    }

    let export_timeline_response = client.request(
        "tools/call",
        json!({
            "name": "export_timeline",
            "arguments": {
                "folder": folder_arg(&workspace),
                "format": "srt",
                "version": user_marker
            }
        }),
    );
    let export_timeline_payload: Value = serde_json::from_str(
        export_timeline_response["result"]["content"][0]["text"]
            .as_str()
            .expect("export_timeline payload text"),
    )
    .expect("export_timeline payload json");
    assert_eq!(export_timeline_response["result"]["isError"], true);
    assert_eq!(
        export_timeline_payload["error"]["code"],
        "revision_not_found"
    );
    assert_eq!(
        export_timeline_payload["error"]["message"],
        "无法导出指定版本"
    );
    assert_json_no_text_markers(
        &export_timeline_response,
        &markers,
        "export_timeline marker",
    );

    let (is_error, preview_bad_version, preview_bad_version_response) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "preview",
            "input": {"version": user_marker}
        }),
    );
    assert!(is_error);
    assert_eq!(preview_bad_version["error"]["code"], "revision_not_found");
    assert_eq!(preview_bad_version["error"]["message"], "无法定位指定版本");
    assert_json_no_text_markers(
        &preview_bad_version_response,
        &markers,
        "preview unknown version marker",
    );

    let (is_error, import_payload, import_response) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "import",
            "input": {"kind": "video", "path": format!("不存在 目录/{user_marker}.mp4")}
        }),
    );
    assert!(is_error);
    assert_eq!(import_payload["error"]["code"], "unauthorized_path");
    assert_json_no_text_markers(&import_response, &markers, "import marker path");

    let (is_error, timeline_transcribe_payload, timeline_transcribe_response) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "transcribe",
            "input": {
                "target": "timeline",
                "id": user_marker,
                "language": "zh",
                "force": false,
                "words_for": [],
                "compact": true
            }
        }),
    );
    assert!(is_error, "timeline transcribe with bad id must fail");
    assert_eq!(timeline_transcribe_payload["error"]["code"], "action_failed");
    assert_eq!(timeline_transcribe_payload["error"]["message"], "语音转写失败");
    assert_json_no_text_markers(
        &timeline_transcribe_response,
        &markers,
        "transcribe timeline bad id marker",
    );

    let (is_error, retry_bad_version_payload, retry_bad_version_response) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "preview",
            "input": {"version": user_marker, "retry": true}
        }),
    );
    assert!(is_error, "preview retry bad version must fail");
    assert_eq!(retry_bad_version_payload["error"]["code"], "revision_not_found");
    assert_eq!(retry_bad_version_payload["error"]["message"], "无法定位指定版本");
    assert_json_no_text_markers(
        &retry_bad_version_response,
        &markers,
        "preview retry bad version marker",
    );

    let (is_error, export_bad_version_payload, export_bad_version_response) =
        export_call(&mut client, &workspace, "srt", Some(user_marker), None, None);
    assert!(is_error, "export bad version must fail");
    assert_eq!(export_bad_version_payload["error"]["code"], "revision_not_found");
    assert_eq!(export_bad_version_payload["error"]["message"], "无法定位指定版本");
    assert_json_no_text_markers(
        &export_bad_version_response,
        &markers,
        "export bad version marker",
    );

    let escape_export = format!("../{user_marker}.srt");
    let (is_error, export_bad_path_payload, export_bad_path_response) =
        export_call(&mut client, &workspace, "srt", Some("v1"), Some(&escape_export), None);
    assert!(is_error, "export escape path must fail");
    assert_eq!(export_bad_path_payload["error"]["code"], "unauthorized_path");
    assert_eq!(
        export_bad_path_payload["error"]["message"],
        "路径不能包含父目录或根前缀"
    );
    assert_json_no_text_markers(
        &export_bad_path_response,
        &markers,
        "export path marker",
    );

    let missing_folder = temp
        .path()
        .join(format!("{folder_marker} 不存在"))
        .to_string_lossy()
        .into_owned();
    for tool_name in ["project_open", "project_locate", "inspect_project"] {
        let response = client.request(
            "tools/call",
            json!({"name": tool_name, "arguments": {"folder": missing_folder}}),
        );
        let result = response["result"].clone();
        assert_eq!(result["isError"], true, "{tool_name}: {response}");
        assert_json_no_text_markers(&response, &markers, &format!("{tool_name} folder marker"));
    }

    // Async proof replay job with persisted bad code still returns fixed codes.
    let mut bad_manifest = original_manifest.clone();
    bad_manifest["name"] = json!(project_marker);
    bad_manifest["assets"][0]["name"] = json!(asset_marker);
    bad_manifest["previews"][&v1_id] = json!({
        "state": "failed",
        "error": {"code": code_marker, "message": msg_marker}
    });
    let bad_manifest_bytes = serde_json::to_vec(&bad_manifest).unwrap();
    assert_eq!(fs::read(&manifest_path).unwrap(), manifest_bytes);
    fs::write(&manifest_path, &bad_manifest_bytes).unwrap();
    let (is_error, job_submit, _) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "apply_edit",
            "job": true,
            "input": edit_input.clone()
        }),
    );
    assert!(!is_error, "job submit failed: {job_submit}");
    let job_id = job_submit["job_id"].as_str().expect("job id").to_string();
    let job_status = loop {
        let (is_error, status, response) = client.tool("job_status", json!({"job_id": job_id}));
        assert!(!is_error);
        if matches!(status["state"].as_str(), Some("completed" | "failed" | "cancelled")) {
            assert_json_no_text_markers(&response, &markers, "bad-code proof job");
            break status;
        }
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(job_status["state"], "completed");
    assert_eq!(job_status["result"]["error"]["code"], "preview_failed");
    assert_eq!(
        job_status["result"]["commit"]["preview_error"]["code"],
        json!("preview_failed")
    );
    assert_eq!(
        job_status["result"]["commit"]["preview_error"]["message"],
        json!("预览生成失败")
    );
    assert_eq!(fs::read(&manifest_path).unwrap(), bad_manifest_bytes);

    // Corrupt export-ledger fields containing markers never appear in the
    // structured corrupt_ledger error and the original ledger bytes stay intact.
    let ledger_path = project_dir(&data, &project_id).join("export_ledger.json");
    let corrupt_ledger = json!({
        "version": 2,
        "project_id": project_id,
        "entries": [{
            "relative_path": format!("../{ledger_marker}"),
            "format": "srt",
            "source": {
                "kind": "revision_export",
                "format": "srt",
                "revision_id": v1_id,
                "revision_number": 1
            },
            "bytes": 1,
            "sha256": "0".repeat(64)
        }],
        "extra": ledger_marker
    });
    let corrupt_ledger_bytes = serde_json::to_vec(&corrupt_ledger).unwrap();
    fs::write(&ledger_path, &corrupt_ledger_bytes).unwrap();
    let (is_error, ledger_payload, ledger_response) =
        export_call(&mut client, &workspace, "srt", Some("v1"), None, None);
    assert!(is_error, "corrupt ledger must fail");
    assert_eq!(ledger_payload["error"]["code"], "corrupt_ledger");
    assert_json_no_text_markers(&ledger_response, &markers, "corrupt ledger marker");
    assert_eq!(fs::read(&ledger_path).unwrap(), corrupt_ledger_bytes);
    assert!(!workspace.join("cutline-exports").exists());
    fs::remove_file(&ledger_path).unwrap();
    let finished = client.finish();
    finished.assert_clean_success();

    // Preview retry error path: force the worker to fail by removing the
    // project-local source media while persisted preview state carries markers.
    let asset_id = original_manifest["assets"][0]["id"]
        .as_str()
        .expect("asset id")
        .to_string();
    let project_media = project_dir(&data, &project_id)
        .join("media")
        .join(format!("{asset_id}.mp4"));
    assert!(project_media.is_file(), "project media must exist before removal");
    fs::remove_file(&project_media).unwrap();
    let mut retry_manifest = original_manifest.clone();
    retry_manifest["name"] = json!(project_marker);
    retry_manifest["assets"][0]["name"] = json!(asset_marker);
    retry_manifest["previews"][&v1_id] = json!({
        "state": "failed",
        "error": {"code": code_marker, "message": msg_marker}
    });
    fs::write(&manifest_path, serde_json::to_vec(&retry_manifest).unwrap()).unwrap();
    let mut retry_client = StdioClient::spawn(&data, &[]);
    retry_client.initialize();
    open_project(&mut retry_client, &workspace);
    let (is_error, retry_payload, retry_response) = retry_client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "preview",
            "input": {"version": "v1", "retry": true}
        }),
    );
    assert!(is_error, "preview retry with missing media must fail: {retry_payload}");
    assert_eq!(retry_payload["error"]["code"], "preview_failed");
    assert_json_no_text_markers(&retry_response, &markers, "preview retry failure marker");
    let retry_error = &retry_payload["error"]["details"]["preview_error"];
    let retry_code = retry_error["code"].as_str().expect("retry preview_error.code");
    assert_ne!(retry_code, code_marker);
    assert!(
        code_variants.iter().any(|(_, _, expected_code, expected_message)| {
            *expected_code == retry_code && *expected_message == retry_error["message"]
        }),
        "retry preview_error must be whitelisted code + fixed message: {retry_payload}"
    );
    assert_eq!(
        retry_payload["error"]["details"]["preview_path"],
        json!(format!("revisions/{v1_id}/preview.mp4"))
    );
    let finished = retry_client.finish();
    finished.assert_clean_success();

    // Provider configuration text containing a marker is discarded by the
    // fixed provider error template (not echoed into any action error).
    let bad_provider_url = format!("ftp://{provider_marker}.invalid/v1");
    let mut provider_client =
        StdioClient::spawn(&data, &[("CUTLINE_RESPONSES_URL", &bad_provider_url)]);
    provider_client.initialize();
    let (is_error, provider_payload, provider_response) = provider_client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "view_frames",
            "input": {"target": "source", "id": user_marker, "frames": [0]}
        }),
    );
    assert!(is_error, "invalid provider configuration must fail action");
    assert_eq!(provider_payload["error"]["code"], "internal");
    assert_eq!(provider_payload["error"]["message"], "模型服务配置无效");
    assert_json_no_text_markers(&provider_response, &markers, "provider error marker");
    let finished = provider_client.finish();
    finished.assert_clean_success();
}


// ---------------------------------------------------------------------------
// 6j. Unix non-UTF-8 environment variables must not panic, degrade business
//     errors, or leak raw bytes into protocol/stderr output.
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn non_utf8_environment_variables_do_not_panic_degrade_errors_or_leak_bytes() {
    use std::ffi::OsString;
    use std::io::{BufReader, Read as _};
    use std::os::unix::ffi::OsStringExt;
    use std::process::{Command, Stdio};

    let temp = tempfile::tempdir().expect("tempdir");
    let data = temp.path().join("data R7 非UTF8");
    let secret_marker = "SECRET_TOKEN_NONUTF8_R7_MARKER";
    let password_marker = "PASSWORD_NONUTF8_R7_MARKER";
    let ordinary_marker = "ORDINARY_NONUTF8_R7_MARKER";
    let key_marker = "NONUTF8_KEY_R7_MARKER";
    let sensitive_key_value = "NONUTF8_SENSITIVE_KEY_VALUE_R7";
    let sensitive_key_marker = "CUTLINE_R7_SECRET_KEY";
    let missing_marker = "MISSING_FOLDER_NONUTF8_R7_MARKER";
    let secret_value = OsString::from_vec(
        [secret_marker.as_bytes(), b"_", &[0xff]].concat(),
    );
    let password_value = OsString::from_vec(
        [password_marker.as_bytes(), b"_", &[0xfe]].concat(),
    );
    let ordinary_value = OsString::from_vec(
        [ordinary_marker.as_bytes(), b"_", &[0xfd]].concat(),
    );
    let nonutf8_key = OsString::from_vec(
        [key_marker.as_bytes(), b"_", &[0xfc]].concat(),
    );
    let nonutf8_sensitive_key = OsString::from_vec(
        [sensitive_key_marker.as_bytes(), b"_", &[0xfb]].concat(),
    );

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
    command.env("CUTLINE_INTERNAL_TOKEN", &secret_value);
    command.env("CUTLINE_R7_LOGIN_PASSWORD", &password_value);
    command.env("R7_ORDINARY_NONUTF8_VALUE", &ordinary_value);
    command.env(&nonutf8_key, "ordinary-valid-value");
    command.env(&nonutf8_sensitive_key, sensitive_key_value);
    command
        .args(["mcp", "serve", "--data"])
        .arg(&data)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn cutline mcp serve");
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut stderr = child.stderr.take().expect("stderr");
    let stderr_thread = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        bytes
    });
    let mut reader = BufReader::new(stdout);

    fn send(stdin: &mut impl std::io::Write, value: &Value) {
        writeln!(stdin, "{value}").expect("write JSON-RPC line");
        stdin.flush().expect("flush JSON-RPC line");
    }
    fn recv_raw<R: std::io::BufRead>(reader: &mut R) -> Vec<u8> {
        let mut line = Vec::new();
        reader.read_until(b'\n', &mut line).expect("read JSON-RPC line");
        assert!(!line.is_empty(), "server closed stdout before response");
        line
    }
    fn assert_no_marker_bytes(bytes: &[u8], markers: &[&[u8]], label: &str) {
        for marker in markers {
            assert!(
                !bytes.windows(marker.len()).any(|window| window == *marker),
                "{label} leaked non-UTF-8 env marker bytes: {:?}",
                String::from_utf8_lossy(bytes)
            );
        }
    }

    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "b04-nonutf8", "version": "0"}
            }
        }),
    );
    let init_line = recv_raw(&mut reader);
    let init: Value = serde_json::from_slice(&init_line).expect("initialize JSON");
    assert_eq!(init["result"]["serverInfo"]["name"], "cutline", "{init}");
    send(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}),
    );

    let missing = temp
        .path()
        .join(format!("missing-{missing_marker}"));
    let requests = [
        (2, "project_open"),
        (3, "project_locate"),
        (4, "inspect_project"),
    ];
    let mut all_stdout = init_line.clone();
    for (id, tool) in requests {
        send(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {"name": tool, "arguments": {"folder": missing.to_string_lossy()}}
            }),
        );
        let line = recv_raw(&mut reader);
        all_stdout.extend_from_slice(&line);
        let response: Value = serde_json::from_slice(&line).expect("response JSON");
        assert_eq!(response["id"], json!(id), "{tool}: {response}");
        assert!(
            response.get("error").is_none(),
            "{tool}: business failure became JSON-RPC/internal error: {response}"
        );
        assert_ne!(
            response["result"]["isError"],
            json!(false),
            "{tool}: expected business error result: {response}"
        );
        let payload: Value = serde_json::from_str(
            response["result"]["content"][0]["text"]
                .as_str()
                .expect("tool text payload"),
        )
        .expect("tool error payload JSON");
        assert_eq!(payload["ok"], json!(false), "{tool}: {payload}");
        assert_eq!(
            payload["error"]["code"], "unauthorized_directory",
            "{tool}: original business error code must survive: {payload}"
        );
        assert_eq!(
            payload["error"]["message"], "工作区目录不存在或无法访问",
            "{tool}: fixed message must survive: {payload}"
        );
        for forbidden_text in [
            secret_marker,
            password_marker,
            ordinary_marker,
            key_marker,
            sensitive_key_value,
            missing_marker,
            "Internal error",
            "-32603",
            "panicked at",
        ] {
            assert!(
                !line
                    .windows(forbidden_text.len())
                    .any(|window| window == forbidden_text.as_bytes()),
                "{tool}: response leaked {forbidden_text:?}: {}",
                String::from_utf8_lossy(&line)
            );
        }
    }
    drop(stdin);
    let started = Instant::now();
    let status = loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => break status,
            None if started.elapsed() >= Duration::from_secs(30) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("server did not exit after EOF within 30s");
            }
            None => thread::sleep(Duration::from_millis(10)),
        }
    };
    let stderr_bytes = stderr_thread.join().expect("stderr thread");
    assert!(status.success(), "server exited abnormally: {status:?}; stderr={stderr_bytes:?}");
    assert!(
        stderr_bytes.is_empty(),
        "non-UTF-8 env must not print to stderr: {:?}",
        String::from_utf8_lossy(&stderr_bytes)
    );
    let forbidden_marker_bytes: Vec<&[u8]> = vec![
        secret_marker.as_bytes(),
        password_marker.as_bytes(),
        ordinary_marker.as_bytes(),
        key_marker.as_bytes(),
        sensitive_key_value.as_bytes(),
        missing_marker.as_bytes(),
        b"panicked at",
        b"Internal error",
        b"-32603",
    ];
    assert_no_marker_bytes(&all_stdout, &forbidden_marker_bytes, "stdout");
    assert_no_marker_bytes(&stderr_bytes, &forbidden_marker_bytes, "stderr");
}

// ---------------------------------------------------------------------------
// 7. Seven tools, JSON-RPC vs business error layering and redaction
// ---------------------------------------------------------------------------

#[test]
fn seven_tools_error_layers_and_error_redaction() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("工作区 协议 #1 100%");
    fs::create_dir_all(&workspace).expect("workspace");
    let secret = "PRIVATE_TRANSCRIPT_B04_9d71";
    let ordinary = workspace.join("私有 文稿 #1 100%.txt");
    fs::write(&ordinary, format!("{secret}\n")).expect("write secret doc");
    let source = workspace.join("协议 素材 #1 100%.mp4");
    make_clip(&source);
    let occupied = workspace.join("占用 目录 #1");
    fs::create_dir_all(&occupied).expect("occupied");
    let sentinel = occupied.join("哨兵.txt");
    fs::write(&sentinel, b"PROTOCOL-SENTINEL-B04").expect("sentinel");
    let data = temp.path().join("data 协议 #1");
    let token = "b04-fake-internal-token-4e2a";
    let decoy_data = temp.path().join("decoy data");

    let mut client = StdioClient::spawn(&data, &[("CUTLINE_INTERNAL_TOKEN", token)]);
    client.initialize();
    let list = client.request("tools/list", json!({}));
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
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
        ]
    );

    let opened = open_project(&mut client, &workspace);
    let project_id = opened["project"]["id"].as_str().unwrap().to_string();
    let edited = apply_v1(&mut client, &workspace, "协议 第一句 #1 100%");
    assert_eq!(edited["project"]["version_count"], 1);
    let (manifest_bytes, _) = read_manifest(&data, &project_id);
    let root = canonical_string(temp.path());
    let workspace_path = canonical_string(&workspace);
    let data_path = canonical_string(&data);
    let forbidden = vec![
        ("temp root", root),
        ("workspace path", workspace_path.clone()),
        ("data path", data_path),
        ("token", token.to_string()),
        ("secret transcript", secret.to_string()),
        ("decoy data", decoy_data.to_string_lossy().to_string()),
    ];
    let assert_redacted = |response: &Value, label: &str| {
        let text = response.to_string();
        for (name, needle) in &forbidden {
            assert!(
                !text.contains(needle),
                "{label}: response leaked {name} ({needle:?}): {text}"
            );
        }
    };

    let param_errors: Vec<(&str, Value)> = vec![
        ("unknown tool", json!({"name": "shell", "arguments": {}})),
        ("missing name", json!({"arguments": {}})),
        (
            "unknown action",
            json!({"name": "project_task", "arguments": {"folder": workspace_path, "action": "shell"}}),
        ),
        (
            "export missing input",
            json!({"name": "project_task", "arguments": {"folder": workspace_path, "action": "export"}}),
        ),
        (
            "export bad format",
            json!({"name": "project_task", "arguments": {"folder": workspace_path, "action": "export", "input": {"format": "exe"}}}),
        ),
        (
            "export blank path",
            json!({"name": "project_task", "arguments": {"folder": workspace_path, "action": "export", "input": {"format": "srt", "path": "  "}}}),
        ),
        (
            "export unknown field",
            json!({"name": "project_task", "arguments": {"folder": workspace_path, "action": "export", "input": {"format": "srt", "command": "id"}}}),
        ),
        (
            "export job_status rejects job flag",
            json!({"name": "project_task", "arguments": {"folder": workspace_path, "action": "job_status", "job": true, "input": {"job_id": "00000000-0000-4000-8000-000000000000"}}}),
        ),
        (
            "job_status malformed uuid",
            json!({"name": "job_status", "arguments": {"job_id": "not-a-uuid"}}),
        ),
    ];
    for (label, params) in param_errors {
        let response = client.request("tools/call", params);
        let error = response
            .get("error")
            .unwrap_or_else(|| panic!("{label}: expected JSON-RPC error: {response}"));
        assert_eq!(error["code"], -32602, "{label}: {response}");
        assert_redacted(&response, label);
    }

    let business_errors: Vec<(&str, &str, Value, &str)> = vec![
        (
            "missing import",
            "project_task",
            json!({"folder": workspace_path, "action": "import", "input": {"kind": "video", "path": "不存在 素材 #1.mp4"}}),
            "unauthorized_path",
        ),
        (
            "import parent escape",
            "project_task",
            json!({"folder": workspace_path, "action": "import", "input": {"kind": "video", "path": "../outside.mp4"}}),
            "unauthorized_path",
        ),
        (
            "export absolute",
            "project_task",
            json!({"folder": workspace_path, "action": "export", "input": {"format": "srt", "path": format!("{workspace_path}/绝对.srt")}}),
            "unauthorized_path",
        ),
        (
            "export parent escape",
            "project_task",
            json!({"folder": workspace_path, "action": "export", "input": {"format": "srt", "path": "../escape.srt"}}),
            "unauthorized_path",
        ),
        (
            "export occupied directory",
            "project_task",
            json!({"folder": workspace_path, "action": "export", "input": {"format": "srt", "version": "v1", "path": "占用 目录 #1", "overwrite": true}}),
            "unauthorized_path",
        ),
        (
            "export wrong overwrite extension",
            "project_task",
            json!({"folder": workspace_path, "action": "export", "input": {"format": "srt", "version": "v1", "path": "私有 文稿 #1 100%.txt", "overwrite": true}}),
            "unauthorized_path",
        ),
        (
            "export unknown revision",
            "project_task",
            json!({"folder": workspace_path, "action": "export", "input": {"format": "srt", "version": "v99"}}),
            "revision_not_found",
        ),
        (
            "unknown job status",
            "job_status",
            json!({"job_id": "11111111-1111-4111-8111-111111111111"}),
            "job_not_found",
        ),
        (
            "unknown job cancel",
            "job_cancel",
            json!({"job_id": "22222222-2222-4222-8222-222222222222"}),
            "job_not_found",
        ),
        (
            "project mismatch",
            "project_task",
            json!({"folder": workspace_path, "action": "preview", "input": {"version": "v1", "project_id": "33333333-3333-4333-8333-333333333333"}}),
            "project_mismatch",
        ),
    ];
    for (label, tool, arguments, code) in business_errors {
        let response = client.tool_response(tool, arguments);
        assert!(
            response.get("error").is_none(),
            "{label}: business error must not be JSON-RPC error: {response}"
        );
        let result = &response["result"];
        assert_eq!(result["isError"], true, "{label}: {response}");
        let payload: Value = serde_json::from_str(
            result["content"][0]["text"].as_str().expect("text"),
        )
        .expect("payload JSON");
        assert_eq!(payload["ok"], false, "{label}");
        assert_eq!(payload["error"]["code"], code, "{label}: {payload}");
        assert!(
            payload["error"]["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty()),
            "{label}"
        );
        assert_redacted(&response, label);
    }
    assert_eq!(read_manifest(&data, &project_id).0, manifest_bytes);
    assert_eq!(fs::read(&sentinel).unwrap(), b"PROTOCOL-SENTINEL-B04");
    assert_eq!(
        fs::read(&ordinary).unwrap(),
        format!("{secret}\n").as_bytes()
    );
    let finished = client.finish();
    finished.assert_clean_success();
    assert!(!decoy_data.exists(), "CUTLINE_DATA decoy must be ignored");
}
