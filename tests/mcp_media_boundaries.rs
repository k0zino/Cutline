//! A02 / R04 media file boundary tests for the real stdio MCP server.
//!
//! Every fixture lives in a fresh temporary directory: two independent
//! workspaces, one data directory, a synthetic source clip, an existing
//! delivery target and ordinary Chinese-path files. Assertions compare the
//! before/after workspace tree (bytes + sha256), source bytes and the project
//! manifest diff.
//!
//! Tests encode the contract in docs/alpha/CONTRACTS.md K3 and VERIFY.md R04.
//! Expected failures are intentionally left in the isolated A02 copy for B04;
//! they must not be merged into the shared line as passing tests.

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
    session::publish::sha256_hex,
};
use serde_json::{Map, Value, json};

const TEST_DEADLINE: Duration = Duration::from_secs(90);
const REQUEST_DEADLINE: Duration = Duration::from_secs(40);

// ---------------------------------------------------------------------------
// Real stdio child with a hard deadline and kill-on-drop cleanup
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
            .unwrap_or_else(|| panic!("A02 test exceeded total deadline {TEST_DEADLINE:?}"))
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
                "clientInfo": {"name": "a02-media", "version": "0"}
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
        let lines = self.stdout_thread.take().expect("stdout thread").join().expect("stdout join");
        let stderr = self.stderr_thread.take().expect("stderr thread").join().expect("stderr join");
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
        assert!(self.status.success(), "server exited with {:?}; stderr={:?}", self.status, self.stderr);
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
    path.canonicalize().expect("canonical path").to_str().expect("utf8 path").to_string()
}

fn run_capture_with_timeout(command: &mut Command, label: &str, limit: Duration) -> (ExitStatus, Vec<u8>, Vec<u8>) {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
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
    let (status, _, stderr) = run_capture_with_timeout(&mut command, "ffmpeg make clip", Duration::from_secs(60));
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
    let (status, stdout, stderr) = run_capture_with_timeout(&mut command, "ffprobe frames", Duration::from_secs(30));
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
    let (status, _, stderr) = run_capture_with_timeout(&mut command, "ffmpeg decode", Duration::from_secs(30));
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
    File { len: usize, sha256: String },
    Symlink { target: PathBuf },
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
                    TreeEntry::File { len: bytes.len(), sha256: sha256_hex(&bytes) },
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
            (Some(old), Some(new)) if old != new => lines.push(format!("~ {key}: {old:?} -> {new:?}")),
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
        "{context}: workspace tree changed:\n{}",
        tree_diff(before, after)
    );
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
                revisions.iter().find(|revision| {
                    revision["id"].as_str().is_some_and(|id| id == current)
                })
            })
            .and_then(|revision| revision["number"].as_u64())
    });
    (assets, revisions, current_number)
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

fn import_relative(client: &mut StdioClient, workspace: &Path, relative: &str, name: &str) -> Value {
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

fn export_input(format: &str, version: Option<&str>, path: Option<&str>, overwrite: Option<bool>) -> Value {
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

/// Spawn an already initialized client, open an empty workspace, place a clip
/// in a Chinese relative path and create v1 with one caption.
struct SeededV1 {
    client: StdioClient,
    workspace: PathBuf,
    data: PathBuf,
    project_id: String,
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
    let project_id = opened["project"]["id"].as_str().expect("project id").to_string();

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

    SeededV1 { client, workspace, data, project_id, workspace_clip, v1_caption }
}

// ---------------------------------------------------------------------------
// R04 normal paths, default output_exists, explicit overwrite
// ---------------------------------------------------------------------------

#[test]
fn r04_relative_paths_special_chars_export_default_conflict_and_explicit_overwrite() {
    let temp = tempfile::tempdir().expect("tempdir");
    let source_outside = temp.path().join("sources 源 #1 100%").join("source.mp4");
    fs::create_dir_all(source_outside.parent().expect("source parent")).expect("source dir");
    make_clip(&source_outside);

    let workspace = temp.path().join("工作区 A #1 100%");
    fs::create_dir_all(workspace.join("素材 目录 #1 100%")).expect("workspace");
    let ordinary = workspace.join("文稿 草稿 #1 100%.txt");
    fs::write(&ordinary, "普通中文文稿，不得在导出错误中泄露内容 A02-ORDINARY-1\n").expect("write doc");

    let old_relative = "既有交付/旧 字幕 #1 100%.srt";
    let old_target = workspace.join(old_relative);
    fs::create_dir_all(old_target.parent().expect("old parent")).expect("old delivery dir");
    let old_bytes = b"OLD-DELIVERY-BYTES #1 100% DO NOT TOUCH\n".to_vec();
    fs::write(&old_target, &old_bytes).expect("write old delivery");

    let data = temp.path().join("data A");
    let mut client = StdioClient::spawn(&data, &[]);
    client.initialize();
    let opened = open_project(&mut client, &workspace);
    let project_id = opened["project"]["id"].as_str().expect("project id").to_string();
    let (_, manifest_after_open) = read_manifest(&data, &project_id);
    assert_eq!(manifest_counts(&manifest_after_open), (0, 0, None));

    // Explicit import from a workspace-relative path with Chinese/space/#/%.
    let clip_relative = "素材 目录 #1 100%/clip 素材 #1 100%.mp4";
    let workspace_clip = workspace.join(clip_relative);
    fs::copy(&source_outside, &workspace_clip).expect("copy source into workspace");
    let clip_bytes_before = fs::read(&workspace_clip).expect("read clip");
    let workspace_before_import = snapshot_tree(&workspace);
    let imported = import_relative(&mut client, &workspace, clip_relative, "测试 素材 #1");
    assert_eq!(imported["result"]["alias"], "a1");
    assert_eq!(imported["result"]["kind"], "video");
    assert_eq!(
        fs::read(&workspace_clip).expect("read clip after import"),
        clip_bytes_before,
        "import must not modify the source file"
    );
    let workspace_after_import = snapshot_tree(&workspace);
    assert_tree_unchanged(&workspace_before_import, &workspace_after_import, "import");
    let (_, manifest_after_import) = read_manifest(&data, &project_id);
    assert_eq!(manifest_counts(&manifest_after_import).0, 1, "one imported asset");
    assert_eq!(manifest_counts(&manifest_after_import).1, 0, "no revision yet");

    // v1 with captions; preview is generated by apply_edit for the later MP4 copy.
    let v1_caption = "第一句 #1 100% 空格".to_string();
    let edited = apply_v1(&mut client, &workspace, &v1_caption);
    assert_eq!(edited["project"]["current_revision"]["number"], 1);
    assert_eq!(edited["project"]["version_count"], 1);
    let (manifest_v1_bytes, manifest_v1) = read_manifest(&data, &project_id);
    assert_eq!(manifest_counts(&manifest_v1), (1, 1, Some(1)));
    assert_eq!(
        fs::read(&workspace_clip).expect("read clip after edit"),
        clip_bytes_before,
        "edit must not modify the source file"
    );

    // Normal exports into new subdirectories with Chinese, spaces, #, %.
    let export_dir = "导出 新目录/子 #1 100%";
    let srt_relative = format!("{export_dir}/字幕 #1 100%.srt");
    let fcpxml_relative = format!("{export_dir}/时间线 #1 100%.fcpxml");
    let mp4_relative = format!("{export_dir}/成片 #1 100%.mp4");

    let before_exports = snapshot_tree(&workspace);
    let (is_error, srt, _) = export_call(&mut client, &workspace, "srt", Some("v1"), Some(&srt_relative), None);
    assert!(!is_error, "srt export failed: {srt}");
    assert_eq!(srt["result"]["relative_path"], srt_relative);
    assert_eq!(srt["result"]["version"]["number"], 1);
    let srt_path = workspace.join(&srt_relative);
    let srt_text = fs::read_to_string(&srt_path).expect("read srt export");
    assert!(srt_text.contains(&v1_caption), "SRT text missing caption: {srt_text}");
    let srt_validation = validate_srt_export_text(&srt_text).expect("SRT export must validate");
    assert_eq!(srt_validation.cue_count, 2);

    let (is_error, fcpxml, _) =
        export_call(&mut client, &workspace, "fcpxml", Some("v1"), Some(&fcpxml_relative), None);
    assert!(!is_error, "fcpxml export failed: {fcpxml}");
    assert_eq!(fcpxml["result"]["relative_path"], fcpxml_relative);
    let fcpxml_path = workspace.join(&fcpxml_relative);
    let fcpxml_text = fs::read_to_string(&fcpxml_path).expect("read fcpxml export");
    assert!(fcpxml_text.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
    assert!(fcpxml_text.contains("<fcpxml version=\"1.10\">"));
    assert!(fcpxml_text.contains(&v1_caption));
    validate_fcpxml_export_text(&fcpxml_text).expect("FCPXML export must validate structurally");

    let (is_error, mp4, _) =
        export_call(&mut client, &workspace, "mp4", Some("v1"), Some(&mp4_relative), None);
    assert!(!is_error, "mp4 export failed: {mp4}");
    assert_eq!(mp4["result"]["relative_path"], mp4_relative);
    let mp4_path = workspace.join(&mp4_relative);
    assert!(mp4_path.is_file(), "mp4 export missing: {}", mp4_path.display());
    assert_eq!(probe_video_frames(&mp4_path), 50, "exported MP4 must carry all 50 frames");
    decode_video_file(&mp4_path);

    let after_exports = snapshot_tree(&workspace);
    assert_eq!(
        fs::read(&workspace_clip).expect("read clip after exports"),
        clip_bytes_before,
        "exports must not modify the source clip"
    );
    let (manifest_after_exports_bytes, manifest_after_exports) = read_manifest(&data, &project_id);
    assert_eq!(
        manifest_after_exports_bytes, manifest_v1_bytes,
        "exports must not modify project.json"
    );
    assert_eq!(manifest_counts(&manifest_after_exports), (1, 1, Some(1)));
    // Only the three new export files and their parent directories may appear.
    let allowed_prefix = format!("{export_dir}/");
    for key in after_exports.entries.keys() {
        if before_exports.entries.contains_key(key) {
            continue;
        }
        assert!(
            key.starts_with(&allowed_prefix) || key == "导出 新目录/" || key == "导出 新目录/子 #1 100%/",
            "unexpected new workspace entry after exports: {key}"
        );
        assert!(
            !key.contains(".tmp") && !key.rsplit('/').next().is_some_and(|name| name.starts_with(".tmp")),
            "temporary file left in workspace: {key}"
        );
    }

    // Default conflict: existing old delivery target must stay byte-identical.
    let before_conflict = snapshot_tree(&workspace);
    let (is_error, conflict, _) = export_call(&mut client, &workspace, "srt", Some("v1"), Some(old_relative), None);
    assert!(is_error, "default export over existing target must fail: {conflict}");
    assert_eq!(conflict["ok"], false);
    assert_eq!(conflict["error"]["code"], "output_exists");
    assert_eq!(fs::read(&old_target).expect("old target"), old_bytes, "old target bytes changed");
    let after_conflict = snapshot_tree(&workspace);
    assert_tree_unchanged(&before_conflict, &after_conflict, "default output_exists");

    // Default conflict for the freshly exported SRT path as well.
    let before_conflict_new = snapshot_tree(&workspace);
    let srt_bytes_before = fs::read(&srt_path).expect("srt bytes before conflict");
    let (is_error, conflict_new, _) =
        export_call(&mut client, &workspace, "srt", Some("v1"), Some(&srt_relative), Some(false));
    assert!(is_error, "second export to same path must fail: {conflict_new}");
    assert_eq!(conflict_new["error"]["code"], "output_exists");
    assert_eq!(fs::read(&srt_path).expect("srt bytes after conflict"), srt_bytes_before);
    assert_tree_unchanged(&before_conflict_new, &snapshot_tree(&workspace), "default output_exists (new path)");

    // Coordinator-approved A02 revision (2026-12-27): explicit overwrite
    // only replaces a known export recorded by this application. The
    // pre-existing non-export old delivery file must be rejected with bytes
    // and workspace tree unchanged.
    let before_old_overwrite = snapshot_tree(&workspace);
    let (is_error, rejected_old, _) =
        export_call(&mut client, &workspace, "srt", Some("v1"), Some(old_relative), Some(true));
    assert!(
        is_error,
        "explicit overwrite of an unrecorded old delivery file must be rejected: {rejected_old}"
    );
    assert_eq!(rejected_old["error"]["code"], "unauthorized_path");
    assert_eq!(
        fs::read(&old_target).expect("old target after rejected overwrite"),
        old_bytes,
        "rejected overwrite must preserve non-export old target bytes"
    );
    assert_tree_unchanged(
        &before_old_overwrite,
        &snapshot_tree(&workspace),
        "explicit overwrite of non-export old target",
    );
    assert_eq!(
        read_manifest(&data, &project_id).0,
        manifest_v1_bytes,
        "rejected overwrite must not change manifest"
    );

    // Positive explicit overwrite now targets the previously exported SRT
    // path recorded in the export ledger; replacements stay complete and do
    // not touch manifest/source bytes.
    let before_overwrite = snapshot_tree(&workspace);
    let (is_error, overwritten, _) =
        export_call(&mut client, &workspace, "srt", Some("v1"), Some(&srt_relative), Some(true));
    assert!(!is_error, "explicit overwrite of recorded export failed: {overwritten}");
    let new_srt_bytes = fs::read(&srt_path).expect("overwritten recorded target");
    assert_eq!(new_srt_bytes, srt_bytes_before, "overwritten SRT must be the complete v1 SRT");
    assert_tree_unchanged(
        &before_overwrite,
        &snapshot_tree(&workspace),
        "recorded overwrite of identical v1 output",
    );
    assert_eq!(
        fs::read(&workspace_clip).expect("read clip after overwrite"),
        clip_bytes_before,
        "overwrite must not modify the source clip"
    );
    let (manifest_final_bytes, manifest_final) = read_manifest(&data, &project_id);
    assert_eq!(manifest_final_bytes, manifest_v1_bytes, "exports must not change manifest");
    assert_eq!(manifest_counts(&manifest_final), (1, 1, Some(1)));
    assert!(ordinary.is_file(), "ordinary Chinese document must remain");

    let finished = client.finish();
    finished.assert_clean_success();

    // Positive explicit overwrite with a genuinely changed payload: export v1
    // to a new path (records identity/digest), create v2, then overwrite the
    // recorded export with v2. Only that target file may change.
    let workspace2 = temp.path().join("工作区 A 覆盖 #1 100%");
    fs::create_dir_all(&workspace2).expect("create overwrite workspace");
    let data2 = temp.path().join("data A-overwrite");
    let mut client2 = StdioClient::spawn(&data2, &[]);
    client2.initialize();
    let opened2 = open_project(&mut client2, &workspace2);
    let project2 = opened2["project"]["id"].as_str().expect("project2 id").to_string();
    let clip_dir2 = workspace2.join("素材 目录 #1 100%");
    fs::create_dir_all(&clip_dir2).expect("create overwrite media dir");
    let clip2 = clip_dir2.join("clip 覆盖 #1.mp4");
    fs::copy(&source_outside, &clip2).expect("copy overwrite clip");
    let clip2_bytes = fs::read(&clip2).expect("read overwrite clip");
    import_relative(
        &mut client2,
        &workspace2,
        "素材 目录 #1 100%/clip 覆盖 #1.mp4",
        "覆盖 素材 #1 100%",
    );
    let edited2 = apply_v1(&mut client2, &workspace2, "第一版 字幕 #1 100%");
    assert_eq!(edited2["project"]["current_revision"]["number"], 1);
    let recorded_relative = "可覆盖 既有导出 #1.srt";
    let (is_error, first_export, _) =
        export_call(&mut client2, &workspace2, "srt", Some("v1"), Some(recorded_relative), None);
    assert!(!is_error, "initial recorded export failed: {first_export}");
    let target2 = workspace2.join(recorded_relative);
    let v1_target_bytes = fs::read(&target2).expect("read recorded v1 export");
    assert!(String::from_utf8_lossy(&v1_target_bytes).contains("第一版 字幕 #1 100%"));

    let (is_error, v2, _) = client2.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace2),
            "action": "apply_edit",
            "input": {
                "expected_revision": "v1",
                "caption_ops": [
                    {"op": "add", "start_frame": 30, "end_frame": 40, "text": "第二版 覆盖 导出 #1"}
                ],
                "proof": "none",
                "compact": true
            }
        }),
    );
    assert!(!is_error, "v2 caption edit failed: {v2}");
    assert_eq!(v2["project"]["current_revision"]["number"], 2);
    let (manifest_v2_bytes, manifest_v2) = read_manifest(&data2, &project2);
    assert_eq!(manifest_counts(&manifest_v2), (1, 2, Some(2)));

    let before_second_overwrite = snapshot_tree(&workspace2);
    let (is_error, second_export, _) = export_call(
        &mut client2,
        &workspace2,
        "srt",
        Some("v2"),
        Some(recorded_relative),
        Some(true),
    );
    assert!(!is_error, "recorded explicit overwrite v2 failed: {second_export}");
    assert_eq!(second_export["result"]["version"]["number"], 2);
    let v2_target_bytes = fs::read(&target2).expect("read overwritten v2 export");
    assert_ne!(v2_target_bytes, v1_target_bytes, "overwrite must replace old content");
    assert!(
        String::from_utf8_lossy(&v2_target_bytes).contains("第二版 覆盖 导出 #1"),
        "overwritten SRT must contain complete v2 content"
    );
    let after_second_overwrite = snapshot_tree(&workspace2);
    let diff2: Vec<String> = tree_diff(&before_second_overwrite, &after_second_overwrite)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(diff2.len(), 1, "only the recorded target may change on overwrite: {diff2:?}");
    assert!(
        diff2[0].contains(&format!("~ {recorded_relative}:")),
        "unexpected overwrite diff: {diff2:?}"
    );
    assert_eq!(fs::read(&clip2).expect("read clip2 after overwrite"), clip2_bytes);
    assert_eq!(
        read_manifest(&data2, &project2).0,
        manifest_v2_bytes,
        "overwrite must not change manifest"
    );
    let finished2 = client2.finish();
    finished2.assert_clean_success();
}

// ---------------------------------------------------------------------------
// R04 protection: bound source, aliases, project data, non-regular, escape
// ---------------------------------------------------------------------------

#[test]
fn r04_export_with_overwrite_must_not_overwrite_bound_workspace_source() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("工作区 B 原片保护 #1 100%");
    fs::create_dir_all(&workspace).expect("workspace");
    let source = workspace.join("原片 #1 100%.mp4");
    make_clip(&source);
    let source_bytes = fs::read(&source).expect("source bytes before open");

    let data = temp.path().join("data B");
    let mut client = StdioClient::spawn(&data, &[]);
    client.initialize();
    let opened = open_project(&mut client, &workspace);
    let project_id = opened["project"]["id"].as_str().expect("project id").to_string();
    let (manifest_before_bytes, manifest_before) = read_manifest(&data, &project_id);
    let (assets_before, _, _) = manifest_counts(&manifest_before);
    assert_eq!(assets_before, 1, "auto-synced workspace clip should be one bound asset");
    assert_eq!(
        fs::read(&source).expect("source after open"),
        source_bytes,
        "open must not alter source"
    );

    // Create v1 from the zero-copy bound asset.
    let edited = apply_v1(&mut client, &workspace, "第一句 #1 100%");
    assert_eq!(edited["project"]["current_revision"]["number"], 1);
    let (manifest_v1_bytes, manifest_v1) = read_manifest(&data, &project_id);
    assert_eq!(manifest_counts(&manifest_v1), (1, 1, Some(1)));
    let tree_before = snapshot_tree(&workspace);

    // Contract: the bound source file is never an overwrite target, even with overwrite=true.
    let (is_error, payload, _) = export_call(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some("原片 #1 100%.mp4"),
        Some(true),
    );
    let source_after = fs::read(&source).expect("source after attempted export");
    assert!(
        is_error,
        "overwriting a bound workspace source must be rejected, got success: {payload}; source bytes changed={};\ntree before/after:\n{}",
        source_after != source_bytes,
        tree_diff(&tree_before, &snapshot_tree(&workspace))
    );
    assert_eq!(source_after, source_bytes, "bound source file was modified by export overwrite");
    assert_eq!(
        read_manifest(&data, &project_id).0,
        manifest_v1_bytes,
        "rejected export must not change project manifest"
    );
    assert_eq!(
        source_after.len(),
        source_bytes.len(),
        "source length changed (was {} bytes, now {} bytes, original manifest {} bytes)",
        source_bytes.len(),
        source_after.len(),
        manifest_before_bytes.len()
    );
    let finished = client.finish();
    finished.assert_clean_success();
}

#[test]
fn r04_export_with_overwrite_must_reject_hardlink_alias_of_source() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("工作区 B 别名 #1 100%");
    fs::create_dir_all(&workspace).expect("workspace");
    let source = workspace.join("原片 #1 100%.mp4");
    make_clip(&source);
    let source_bytes = fs::read(&source).expect("source bytes");
    let alias = workspace.join("别名 #1 100%.srt");
    fs::hard_link(&source, &alias).expect("create hardlink alias");

    let data = temp.path().join("data B-alias");
    let mut client = StdioClient::spawn(&data, &[]);
    client.initialize();
    let opened = open_project(&mut client, &workspace);
    let project_id = opened["project"]["id"].as_str().expect("project id").to_string();
    let (_, manifest) = read_manifest(&data, &project_id);
    assert_eq!(manifest_counts(&manifest).0, 1, "only the source video should be bound");
    let edited = apply_v1(&mut client, &workspace, "第一句 #1 100%");
    assert_eq!(edited["project"]["current_revision"]["number"], 1);
    let (manifest_v1_bytes, _) = read_manifest(&data, &project_id);

    let alias_bytes_before = fs::read(&alias).expect("alias bytes before");
    assert_eq!(alias_bytes_before, source_bytes, "hardlink alias starts with source bytes");

    let (is_error, payload, _) = export_call(
        &mut client,
        &workspace,
        "srt",
        Some("v1"),
        Some("别名 #1 100%.srt"),
        Some(true),
    );
    let source_after = fs::read(&source).expect("source after");
    let alias_after = fs::read(&alias).expect("alias after");
    assert!(
        is_error,
        "hardlink alias of a bound source must not be an overwrite target, got: {payload}; alias changed={}",
        alias_after != alias_bytes_before
    );
    assert_eq!(alias_after, alias_bytes_before, "hardlink alias bytes changed");
    assert_eq!(source_after, source_bytes, "original source bytes changed");
    assert_eq!(read_manifest(&data, &project_id).0, manifest_v1_bytes);
    let finished = client.finish();
    finished.assert_clean_success();
}

#[test]
fn r04_protect_project_data_nonregular_targets_and_out_of_bounds_parents() {
    let temp = tempfile::tempdir().expect("tempdir");
    let seeded = seed_v1(temp.path(), "工作区 B 保护 #1 100%", "data B-protect");
    let SeededV1 { mut client, workspace, data, project_id, workspace_clip, .. } = seeded;
    let (manifest_before, manifest_value) = read_manifest(&data, &project_id);
    assert_eq!(manifest_counts(&manifest_value), (1, 1, Some(1)));
    let clip_bytes = fs::read(&workspace_clip).expect("clip bytes");
    let tree_before = snapshot_tree(&workspace);

    // Import: path into the project data directory is rejected.
    let data_decoy = data.join("decoy 数据 #1.mp4");
    fs::copy(&workspace_clip, &data_decoy).expect("copy decoy into data");
    let decoy_bytes = fs::read(&data_decoy).expect("decoy bytes");
    let abs_decoy = canonical_string(&data_decoy);
    let (is_error, payload, _) = client.tool(
        "project_task",
        json!({
            "folder": folder_arg(&workspace),
            "action": "import",
            "input": {"kind": "video", "path": abs_decoy}
        }),
    );
    assert!(is_error, "import from data dir must be rejected: {payload}");
    assert_eq!(payload["error"]["code"], "unauthorized_path");
    assert_eq!(fs::read(&data_decoy).expect("decoy after"), decoy_bytes);
    assert_tree_unchanged(&tree_before, &snapshot_tree(&workspace), "rejected data import");

    // Import: missing file, directory, parent escape, absolute outside path.
    let outside_file = temp.path().join("outside 外部 #1 100%.mp4");
    fs::copy(&workspace_clip, &outside_file).expect("write outside");
    let missing_rel = "不存在 目录 #1/缺失 #1.mp4";
    for (label, path) in [
        ("missing", missing_rel.to_string()),
        ("parent escape", "../outside 外部 #1 100%.mp4".to_string()),
        ("nested escape", "素材 目录 #1 100%/../../outside 外部 #1 100%.mp4".to_string()),
        ("absolute outside", canonical_string(&outside_file)),
        ("directory", canonical_string(&workspace.join("素材 目录 #1 100%"))),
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
        assert_eq!(payload["error"]["code"], "unauthorized_path", "import {label}: {payload}");
    }
    assert_tree_unchanged(&tree_before, &snapshot_tree(&workspace), "rejected imports");
    assert_eq!(read_manifest(&data, &project_id).0, manifest_before, "rejected imports must not change manifest");

    // Export: non-regular target directory is rejected and preserved.
    let occupied_dir = workspace.join("占用 目录 #1");
    fs::create_dir_all(&occupied_dir).expect("occupied dir");
    let sentinel = occupied_dir.join("sentinel 哨兵.txt");
    fs::write(&sentinel, b"DIRECTORY-SENTINEL-A02").expect("write sentinel");
    let tree_before_dir = snapshot_tree(&workspace);
    let (is_error, payload, _) =
        export_call(&mut client, &workspace, "srt", Some("v1"), Some("占用 目录 #1"), Some(true));
    assert!(is_error, "export onto directory must fail: {payload}");
    assert_eq!(payload["error"]["code"], "unauthorized_path");
    assert_eq!(fs::read(&sentinel).expect("sentinel intact"), b"DIRECTORY-SENTINEL-A02");
    assert_tree_unchanged(&tree_before_dir, &snapshot_tree(&workspace), "occupied directory target");

    // Export: out-of-bounds paths (parent components and absolute path).
    let escape_abs = temp.path().join("越界 绝对 #1.srt");
    for (label, path) in [
        ("parent escape", "../越界 父目录 #1.srt".to_string()),
        ("nested parent escape", "导出/../../越界 嵌套 #1.srt".to_string()),
        ("absolute", escape_abs.to_string_lossy().to_string()),
    ] {
        let (is_error, payload, _) =
            export_call(&mut client, &workspace, "srt", Some("v1"), Some(&path), None);
        assert!(is_error, "export {label} must fail: {payload}");
        assert_eq!(payload["error"]["code"], "unauthorized_path", "export {label}: {payload}");
    }
    assert!(!escape_abs.exists(), "absolute escape target must not be created");
    assert!(!temp.path().join("越界 父目录 #1.srt").exists());
    assert!(!temp.path().join("越界 嵌套 #1.srt").exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        // Symlink target alias of the source is rejected and neither link nor source changes.
        let link_target = workspace.join("别名 链接 #1.srt");
        symlink(&workspace_clip, &link_target).expect("symlink alias");
        let before_link = snapshot_tree(&workspace);
        let (is_error, payload, _) =
            export_call(&mut client, &workspace, "srt", Some("v1"), Some("别名 链接 #1.srt"), Some(true));
        assert!(is_error, "symlink alias target must be rejected: {payload}");
        assert_eq!(payload["error"]["code"], "unauthorized_path");
        assert_eq!(fs::read(&workspace_clip).expect("clip after symlink attempt"), clip_bytes);
        assert_tree_unchanged(&before_link, &snapshot_tree(&workspace), "symlink target alias");

        // Import through a symlink that leaves the workspace is rejected.
        let outside_link = workspace.join("外部 链接 #1.mp4");
        symlink(&outside_file, &outside_link).expect("symlink outside file");
        let tree_before_import_link = snapshot_tree(&workspace);
        let (is_error, payload, _) = client.tool(
            "project_task",
            json!({
                "folder": folder_arg(&workspace),
                "action": "import",
                "input": {"kind": "video", "path": "外部 链接 #1.mp4"}
            }),
        );
        assert!(is_error, "symlink import from outside must fail: {payload}");
        assert_eq!(payload["error"]["code"], "unauthorized_path");
        assert_tree_unchanged(&tree_before_import_link, &snapshot_tree(&workspace), "symlink import");
    }

    assert_eq!(read_manifest(&data, &project_id).0, manifest_before, "rejected operations must not change manifest");
    assert_eq!(fs::read(&workspace_clip).expect("clip final"), clip_bytes);
    let finished = client.finish();
    finished.assert_clean_success();
}

#[test]
fn r04_export_rejection_must_not_create_directories_outside_workspace() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("tempdir");
        let seeded = seed_v1(temp.path(), "工作区 B 越界目录 #1 100%", "data B-escape-dirs");
        let SeededV1 { mut client, workspace, data, project_id, .. } = seeded;
        let (manifest_before, _) = read_manifest(&data, &project_id);
        let tree_before = snapshot_tree(&workspace);
        let data_tree_before = snapshot_tree(&data);

        let outside = temp.path().join("范围外 目录 #1");
        fs::create_dir_all(&outside).expect("outside dir");
        let outside_link = workspace.join("外部 目录 链接");
        symlink(&outside, &outside_link).expect("symlink outside dir");
        let data_link = workspace.join("数据 目录 链接");
        symlink(&data, &data_link).expect("symlink data dir");

        // Parent directory must be validated before creating missing components.
        let outside_path = "外部 目录 链接/新建 子目录 #1/泄漏 #1.srt";
        let (is_error_outside, payload_outside, _) =
            export_call(&mut client, &workspace, "srt", Some("v1"), Some(outside_path), None);
        let outside_child = outside.join("新建 子目录 #1");

        let data_path = "数据 目录 链接/泄漏 目录 #1/工程泄漏 #1.srt";
        let (is_error_data, payload_data, _) =
            export_call(&mut client, &workspace, "srt", Some("v1"), Some(data_path), None);
        let data_child = data.join("泄漏 目录 #1");

        let mut violations = Vec::new();
        if !is_error_outside || payload_outside["error"]["code"] != "unauthorized_path" {
            violations.push(format!("outside symlink request not rejected as unauthorized_path: {payload_outside}"));
        }
        if outside_child.exists() {
            violations.push(format!(
                "rejected export created directory outside workspace: {}",
                outside_child.display()
            ));
        }
        if !is_error_data || payload_data["error"]["code"] != "unauthorized_path" {
            violations.push(format!("data symlink request not rejected as unauthorized_path: {payload_data}"));
        }
        if data_child.exists() {
            violations.push(format!(
                "rejected export created directory inside Cutline data dir: {}",
                data_child.display()
            ));
        }

        // Clean solely the symlinks created by this test before final comparison.
        fs::remove_file(&outside_link).expect("remove outside symlink");
        fs::remove_file(&data_link).expect("remove data symlink");
        if !violations.is_empty() {
            panic!(
                "export escape validation created filesystem side effects:\n{}\nworkspace diff:\n{}\ndata diff:\n{}",
                violations.join("\n"),
                tree_diff(&tree_before, &snapshot_tree(&workspace)),
                tree_diff(&data_tree_before, &snapshot_tree(&data))
            );
        }
        assert_tree_unchanged(&tree_before, &snapshot_tree(&workspace), "escape rejection workspace");
        assert_eq!(read_manifest(&data, &project_id).0, manifest_before);
        let finished = client.finish();
        finished.assert_clean_success();
    }
}

#[test]
fn r04_overwrite_readonly_parent_preserves_old_target() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let seeded = seed_v1(temp.path(), "工作区 B 只读父目录 #1 100%", "data B-readonly-parent");
        let SeededV1 { mut client, workspace, data, project_id, .. } = seeded;
        let (manifest_before, _) = read_manifest(&data, &project_id);
        let dir = workspace.join("只读 目录 #1");
        fs::create_dir_all(&dir).expect("readonly dir");
        let target = dir.join("旧 导出 #1.srt");
        let old_bytes = b"READONLY-PARENT-OLD-BYTES A02\n".to_vec();
        fs::write(&target, &old_bytes).expect("write old target");
        let tree_before = snapshot_tree(&workspace);

        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).expect("chmod dir readonly");
        let result = export_call(&mut client, &workspace, "srt", Some("v1"), Some("只读 目录 #1/旧 导出 #1.srt"), Some(true));
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("restore dir permissions");

        let (is_error, payload, _) = result;
        assert!(is_error, "overwrite inside read-only parent must fail: {payload}");
        assert_eq!(payload["error"]["code"], "action_failed");
        assert_eq!(fs::read(&target).expect("old target"), old_bytes, "old target bytes must survive");
        assert_tree_unchanged(&tree_before, &snapshot_tree(&workspace), "readonly parent failure");
        assert_eq!(read_manifest(&data, &project_id).0, manifest_before);
        let finished = client.finish();
        finished.assert_clean_success();
    }
}

#[test]
fn r04_overwrite_readonly_target_must_preserve_old_target() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let seeded = seed_v1(temp.path(), "工作区 B 只读目标 #1 100%", "data B-readonly-target");
        let SeededV1 { mut client, workspace, .. } = seeded;
        let target = workspace.join("只读 目标 #1.srt");
        let old_bytes = b"READONLY-TARGET-OLD-BYTES A02\n".to_vec();
        fs::write(&target, &old_bytes).expect("write old target");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o444)).expect("chmod target readonly");
        let tree_before = snapshot_tree(&workspace);

        let (is_error, payload, _) =
            export_call(&mut client, &workspace, "srt", Some("v1"), Some("只读 目标 #1.srt"), Some(true));
        let bytes_after = fs::read(&target).expect("read target after");
        let mode_after = fs::metadata(&target).expect("metadata").permissions().mode() & 0o777;
        // Always restore writable mode so tempdir cleanup works.
        let _ = fs::set_permissions(&target, fs::Permissions::from_mode(0o644));

        assert!(
            is_error,
            "explicit overwrite must treat a read-only old target as non-replaceable; got success: {payload}; old bytes preserved={}; mode_after={mode_after:o};\ntree diff:\n{}",
            bytes_after == old_bytes,
            tree_diff(&tree_before, &snapshot_tree(&workspace))
        );
        assert_eq!(payload["error"]["code"], "action_failed");
        assert_eq!(bytes_after, old_bytes, "read-only old target must stay byte-identical");
        let finished = client.finish();
        finished.assert_clean_success();
    }
}

// ---------------------------------------------------------------------------
// R04 reopen identity, asset count, fixed-version queued export
// ---------------------------------------------------------------------------

#[test]
fn r04_reopen_identity_and_auto_synced_asset_count_stable() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("工作区 B 重开 #1 100%");
    fs::create_dir_all(&workspace).expect("workspace");
    let source = workspace.join("重开 原片 #1 100%.mp4");
    make_clip(&source);
    let data = temp.path().join("data B-reopen");

    let mut client = StdioClient::spawn(&data, &[]);
    client.initialize();
    let first = open_project(&mut client, &workspace);
    let project_id = first["project"]["id"].as_str().expect("project id").to_string();
    let (manifest_after_first, manifest_first) = read_manifest(&data, &project_id);
    let (assets_first, revisions_first, _) = manifest_counts(&manifest_first);
    assert_eq!((assets_first, revisions_first), (1, 0));

    let second = open_project(&mut client, &workspace);
    assert_eq!(second["project"]["id"], project_id);
    assert_eq!(second["project"]["created"], false);
    let (manifest_after_second, manifest_second) = read_manifest(&data, &project_id);
    assert_eq!(manifest_after_second, manifest_after_first, "reopen must not rewrite manifest");
    assert_eq!(manifest_counts(&manifest_second), (1, 0, None));
    assert_eq!(fs::read(&source).expect("source after reopen"), fs::read(&source).expect("source again"));
    let finished = client.finish();
    finished.assert_clean_success();

    // A second client process opening the same data/workspace sees the same identity.
    let mut other = StdioClient::spawn(&data, &[]);
    other.initialize();
    let third = open_project(&mut other, &workspace);
    assert_eq!(third["project"]["id"], project_id);
    assert_eq!(third["project"]["created"], false);
    let (_, manifest_third) = read_manifest(&data, &project_id);
    assert_eq!(manifest_counts(&manifest_third), (1, 0, None), "second client must not duplicate assets");
    let finished = other.finish();
    finished.assert_clean_success();
}

#[test]
fn r04_reopen_after_explicit_import_must_not_duplicate_asset() {
    let temp = tempfile::tempdir().expect("tempdir");
    let seeded = seed_v1(temp.path(), "工作区 B 重开导入 #1 100%", "data B-reopen-import");
    let SeededV1 { mut client, workspace, data, project_id, .. } = seeded;
    let (_, manifest_before) = read_manifest(&data, &project_id);
    assert_eq!(manifest_counts(&manifest_before).0, 1, "explicit import yields one asset");

    let reopened = open_project(&mut client, &workspace);
    assert_eq!(reopened["project"]["id"], project_id);
    let (_, manifest_after) = read_manifest(&data, &project_id);
    let (assets_after, _, _) = manifest_counts(&manifest_after);
    assert_eq!(
        assets_after, 1,
        "reopening after explicit workspace import must not re-import the same file as another asset; manifest counts before={:?} after={:?}",
        manifest_counts(&manifest_before),
        manifest_counts(&manifest_after)
    );
    let finished = client.finish();
    finished.assert_clean_success();
}

#[test]
fn r04_reopen_after_mp4_export_must_not_import_export_as_asset() {
    let temp = tempfile::tempdir().expect("tempdir");
    let seeded = seed_v1(temp.path(), "工作区 B 重开导出 #1 100%", "data B-reopen-mp4");
    let SeededV1 { mut client, workspace, data, project_id, workspace_clip, .. } = seeded;
    let (is_error, payload, _) = export_call(
        &mut client,
        &workspace,
        "mp4",
        Some("v1"),
        Some("导出 成片 #1 100%.mp4"),
        None,
    );
    assert!(!is_error, "mp4 export failed: {payload}");
    // Remove the explicitly imported workspace copy so the only video in the
    // workspace at reopen is the exported delivery MP4.
    fs::remove_file(&workspace_clip).expect("remove imported workspace source copy");
    let (_, manifest_before) = read_manifest(&data, &project_id);
    assert_eq!(manifest_counts(&manifest_before).0, 1);

    let reopened = open_project(&mut client, &workspace);
    assert_eq!(reopened["project"]["id"], project_id);
    let (_, manifest_after) = read_manifest(&data, &project_id);
    let (assets_after, _, _) = manifest_counts(&manifest_after);
    assert_eq!(
        assets_after, 1,
        "reopening must not auto-import an exported MP4 as a new source asset; manifest counts before={:?} after={:?}",
        manifest_counts(&manifest_before),
        manifest_counts(&manifest_after)
    );
    let finished = client.finish();
    finished.assert_clean_success();
}

#[test]
fn r04_queued_v1_export_stays_fixed_after_v2_created() {
    let temp = tempfile::tempdir().expect("tempdir");
    let seeded = seed_v1(temp.path(), "工作区 B 固定版本 #1 100%", "data B-fixed-version");
    let SeededV1 { mut client, workspace, data, project_id, v1_caption, .. } = seeded;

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
    assert_eq!(job["tool"], "project_task");
    assert_eq!(job["command"], "project.task");
    let job_id = job["job_id"].as_str().expect("job id").to_string();

    // Create v2 immediately after the v1 export was queued.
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
        if matches!(status["state"].as_str(), Some("completed" | "failed" | "cancelled")) {
            break status;
        }
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(status["state"], "completed", "v1 export job failed: {status}");
    let exported = &status["result"]["result"];
    assert_eq!(exported["version"]["number"], 1, "queued export must stay on v1: {exported}");
    assert_eq!(exported["relative_path"], "cutline-exports/cutline-v1.srt");
    let file = workspace.join("cutline-exports/cutline-v1.srt");
    let text = fs::read_to_string(&file).expect("read v1 export");
    assert!(text.contains(&v1_caption), "v1 export missing v1 caption: {text}");
    assert!(!text.contains("remove"), "unexpected caption content: {text}");

    let (_, manifest) = read_manifest(&data, &project_id);
    assert_eq!(manifest_counts(&manifest), (1, 2, Some(2)), "project must now have v2 current");
    let finished = client.finish();
    finished.assert_clean_success();
}

// ---------------------------------------------------------------------------
// R04/R05 protocol tool list, error layering and redaction
// ---------------------------------------------------------------------------

fn assert_no_secret_leak(response: &Value, forbidden: &[(&str, String)], label: &str) {
    let text = response.to_string();
    for (name, needle) in forbidden {
        assert!(
            !text.contains(needle),
            "{label}: response leaked {name} ({needle:?}): {text}"
        );
    }
}

#[test]
fn tools_list_error_layers_and_error_redaction() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("工作区 协议 #1 100%");
    fs::create_dir_all(&workspace).expect("workspace");
    let secret_text = "PRIVATE_TRANSCRIPT_SECRET_A02_7f3c";
    let ordinary = workspace.join("私有 文稿 #1 100%.txt");
    fs::write(&ordinary, format!("{secret_text}\n")).expect("write secret doc");
    let protocol_clip = workspace.join("协议 素材 #1 100%.mp4");
    make_clip(&protocol_clip);
    let data = temp.path().join("data 协议 #1");
    let token = "a02-fake-internal-token-9d1e";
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
        ],
        "top-level tool list must stay at the existing seven tools"
    );

    let _ = open_project(&mut client, &workspace);
    let edited = apply_v1(&mut client, &workspace, "协议 第一句 #1 100%");
    assert_eq!(edited["project"]["current_revision"]["number"], 1);
    let root = canonical_string(temp.path());
    let workspace_path = canonical_string(&workspace);
    let data_path = canonical_string(&data);
    let forbidden = vec![
        ("temp root", root.clone()),
        ("workspace path", workspace_path.clone()),
        ("data path", data_path.clone()),
        ("token", token.to_string()),
        ("secret transcript", secret_text.to_string()),
        ("decoy data", decoy_data.to_string_lossy().to_string()),
    ];

    // JSON-RPC parameter errors are -32602 and never leak workspace/data/token/content.
    let param_error_cases: Vec<(&str, Value)> = vec![
        ("unknown tool", json!({"name": "bash", "arguments": {}})),
        ("missing name", json!({"arguments": {}})),
        ("project_task unknown action", json!({"name": "project_task", "arguments": {"folder": workspace_path, "action": "shell"}})),
        ("project_task unknown input field", json!({"name": "project_task", "arguments": {"folder": workspace_path, "action": "export", "input": {"format": "srt", "command": "id"}}})),
        ("export format invalid", json!({"name": "project_task", "arguments": {"folder": workspace_path, "action": "export", "input": {"format": "exe"}}})),
        ("import empty path", json!({"name": "project_task", "arguments": {"folder": workspace_path, "action": "import", "input": {"kind": "video", "path": "  "}}})),
        ("job_status malformed uuid", json!({"name": "job_status", "arguments": {"job_id": "not-a-uuid"}})),
        ("project_task job_status rejects job flag", json!({"name": "project_task", "arguments": {"folder": workspace_path, "action": "job_status", "job": true, "input": {"job_id": "00000000-0000-4000-8000-000000000000"}}})),
    ];
    for (label, params) in param_error_cases {
        let response = client.request("tools/call", params);
        let error = response.get("error").unwrap_or_else(|| panic!("{label}: expected JSON-RPC error: {response}"));
        assert_eq!(error["code"], -32602, "{label}: wrong JSON-RPC error code: {response}");
        assert_no_secret_leak(&response, &forbidden, label);
    }

    // Valid arguments that fail later are business tool errors (isError + stable code).
    let missing_import = "不存在 素材 #1/缺失 #1.mp4";
    let business_cases: Vec<(&str, &str, Value, &str)> = vec![
        (
            "missing import",
            "project_task",
            json!({"folder": workspace_path, "action": "import", "input": {"kind": "video", "path": missing_import}}),
            "unauthorized_path",
        ),
        (
            "import parent escape",
            "project_task",
            json!({"folder": workspace_path, "action": "import", "input": {"kind": "video", "path": "../outside.mp4"}}),
            "unauthorized_path",
        ),
        (
            "export absolute path",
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
            "unknown revision",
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
    for (label, tool, arguments, code) in business_cases {
        let response = client.tool_response(tool, arguments);
        assert!(response.get("error").is_none(), "{label}: business error must not be JSON-RPC error: {response}");
        let result = &response["result"];
        assert_eq!(result["isError"], true, "{label}: expected isError: {response}");
        let payload: Value = serde_json::from_str(result["content"][0]["text"].as_str().expect("text")).expect("payload JSON");
        assert_eq!(payload["ok"], false, "{label}");
        assert_eq!(payload["error"]["code"], code, "{label}: payload={payload}");
        assert!(payload["error"]["message"].as_str().is_some_and(|message| !message.is_empty()));
        assert_no_secret_leak(&response, &forbidden, label);
    }

    // Successful errors on existing paths do not echo private absolute paths or tokens.
    let finished = client.finish();
    finished.assert_clean_success();
    assert!(!decoy_data.exists(), "CUTLINE_DATA decoy must be ignored");
}
