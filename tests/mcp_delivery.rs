//! D02 end-to-end delivery tests over the real `cutline mcp serve` stdio
//! binary: T01-equivalent multi-track timeline built through MCP, fixed-version
//! package delivery, XML/SRT semantic checks, idempotent resend, overwrite
//! protection, move/relink validation, missing-media failure preservation,
//! pure-project no-preview export, async revision pinning and cancellation.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead as _, BufReader, Read as _, Write as _},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use cutline::{
    export::{
        bundle::{
            DELIVERY_COMPATIBILITY_DETAIL_JSON, DELIVERY_VERSION_INFO_RELATIVE_PATH,
            extract_fcpxml_media_refs, relink_delivery_package_fcpxml,
            validate_delivery_package_references,
        },
        delivery::decode_delivery_file_uri,
        package::{
            DELIVERY_FCPXML_RELATIVE_PATH, DELIVERY_MANIFEST_FILENAME,
            DELIVERY_PUBLISH_REPORT_JSON, DELIVERY_SRT_RELATIVE_PATH,
        },
    },
    mcp::{
        ApplicationHandler, McpServer, ToolCall, ToolError, ToolFuture, ToolHandler,
        tools::{PrepareJobFuture, ProjectTaskAction, TaskExportFormat},
    },
    session::publish::sha256_hex,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const WAIT_DEADLINE: Duration = Duration::from_secs(120);

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn cutline_binary() -> PathBuf {
    match std::env::var_os("CUTLINE_BIN") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from(env!("CARGO_BIN_EXE_cutline")),
    }
}

fn real_tool(name: &str) -> PathBuf {
    let output = Command::new("sh")
        .args(["-c", &format!("command -v {name}")])
        .output()
        .unwrap_or_else(|error| panic!("resolve {name}: {error}"));
    assert!(output.status.success(), "missing tool {name}");
    PathBuf::from(String::from_utf8(output.stdout).expect("utf8 path").trim())
}

fn write_executable(path: &Path, content: &str) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::write(path, content).unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).unwrap();
    }
    #[cfg(not(unix))]
    {
        let _ = (path, content);
    }
}

fn preview_failing_ffmpeg(dir: &Path) -> PathBuf {
    let real = real_tool("ffmpeg");
    let wrapper = dir.join("ffmpeg-fail-preview.sh");
    write_executable(
        &wrapper,
        &format!(
            "#!/bin/sh\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    *preview.mp4*) echo 'simulated preview failure' >&2; exit 1;;\n  esac\ndone\nexec '{}' \"$@\"\n",
            real.display()
        ),
    );
    wrapper
}

fn logging_tool(dir: &Path, name: &str, log: &Path) -> PathBuf {
    let wrapper = dir.join(format!("{name}-logger.sh"));
    write_executable(
        &wrapper,
        &format!(
            "#!/bin/sh\nprintf '%s %s\\n' '{}' \"$*\" >> '{}'\nexit 42\n",
            name,
            log.display()
        ),
    );
    wrapper
}

fn make_av(path: &Path, duration_seconds: u32) {
    let ffmpeg = real_tool("ffmpeg");
    let status = Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=size=160x90:rate=25:duration={duration_seconds}"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:sample_rate=48000:duration={duration_seconds}"),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-shortest",
        ])
        .arg(path)
        .status()
        .expect("run ffmpeg make_av");
    assert!(status.success(), "ffmpeg failed to create {}", path.display());
}

fn make_wav(path: &Path, duration_seconds: u32) {
    let ffmpeg = real_tool("ffmpeg");
    let status = Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=220:sample_rate=48000:duration={duration_seconds}"),
            "-ac",
            "2",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(path)
        .status()
        .expect("run ffmpeg make_wav");
    assert!(status.success(), "ffmpeg failed to create {}", path.display());
}

struct McpClient {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    stdout_thread: Option<thread::JoinHandle<String>>,
    stderr_thread: Option<thread::JoinHandle<String>>,
    next_id: u64,
}

impl McpClient {
    fn spawn(data: &Path, env: &[(&str, String)]) -> Self {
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
        for (key, value) in env {
            command.env(key, value);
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
        let stderr = child.stderr.take().expect("child stderr");
        let (tx, lines) = mpsc::channel();
        let stdout_thread = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut collected = String::new();
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end_matches(['\n', '\r']).to_string();
                        collected.push_str(&trimmed);
                        collected.push('\n');
                        if tx.send(trimmed).is_err() {
                            break;
                        }
                    }
                }
            }
            collected
        });
        let stderr_thread = thread::spawn(move || {
            let mut reader = stderr;
            let mut text = String::new();
            let _ = reader.read_to_string(&mut text);
            text
        });
        Self {
            child: Some(child),
            stdin: Some(stdin),
            lines,
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
            next_id: 1,
        }
    }

    fn send_value(&mut self, value: &Value) {
        let text = serde_json::to_string(value).expect("serialize JSON-RPC");
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{text}").expect("write JSON-RPC");
        stdin.flush().expect("flush JSON-RPC");
    }

    fn rpc_with_id(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send_value(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let line = self
            .lines
            .recv_timeout(WAIT_DEADLINE)
            .unwrap_or_else(|error| panic!("timed out waiting for {method}: {error}"));
        let value: Value = serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("stdout line is not JSON ({error}): {line}"));
        assert_eq!(value["id"], json!(id), "JSON-RPC response id mismatch: {value}");
        value
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.rpc_with_id(id, method, params)
    }

    fn initialize(&mut self) -> Value {
        let response = self.rpc(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "d02-mcp-delivery", "version": "0"}
            }),
        );
        assert_eq!(
            response["result"]["serverInfo"]["name"],
            json!("cutline"),
            "initialize failed: {response}"
        );
        self.send_value(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }));
        response
    }

    fn tool(&mut self, name: &str, arguments: Value) -> (bool, Value) {
        let response = self.rpc("tools/call", json!({"name": name, "arguments": arguments}));
        if let Some(error) = response.get("error") {
            panic!("JSON-RPC error for {name}: {error}");
        }
        let result = &response["result"];
        let is_error = result["isError"].as_bool().expect("tools/call isError");
        let text = result["content"][0]["text"].as_str().expect("tool text");
        let payload: Value = serde_json::from_str(text).expect("tool text JSON");
        (is_error, payload)
    }

    fn project_task(
        &mut self,
        folder: &str,
        action: &str,
        input: Option<Value>,
        job: bool,
    ) -> (bool, Value) {
        let mut arguments = json!({"folder": folder, "action": action});
        if let Some(input) = input {
            arguments["input"] = input;
        }
        if job {
            arguments["job"] = json!(true);
        }
        self.tool("project_task", arguments)
    }

    fn finish(mut self) -> (ExitStatus, String, String) {
        drop(self.stdin.take());
        let status = self
            .child
            .take()
            .expect("child")
            .wait()
            .expect("wait server child");
        let stdout = self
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
        (status, stdout, stderr)
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if let Some(mut child) = self.child.take() {
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
                let _ = child.wait();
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

fn expect_ok(reply: (bool, Value), what: &str) -> Value {
    let (is_error, payload) = reply;
    assert!(!is_error, "{what}: expected ok, got {payload}");
    assert_eq!(payload["ok"], json!(true), "{what}: {payload}");
    payload
}

fn expect_error(reply: (bool, Value), code: &str, what: &str) -> Value {
    let (is_error, payload) = reply;
    assert!(is_error, "{what}: expected error {code}, got {payload}");
    assert_eq!(payload["ok"], json!(false), "{what}: {payload}");
    assert_eq!(payload["error"]["code"], json!(code), "{what}: {payload}");
    payload
}

fn folder_arg(workspace: &Path) -> String {
    workspace
        .canonicalize()
        .expect("canonical workspace")
        .to_str()
        .expect("utf8 workspace")
        .to_string()
}

fn manifest_path(data: &Path, project_id: &str) -> PathBuf {
    data.join("projects").join(project_id).join("project.json")
}

fn manifest_value(data: &Path, project_id: &str) -> Value {
    serde_json::from_slice(&fs::read(manifest_path(data, project_id)).expect("read project.json"))
        .expect("parse project.json")
}

fn read_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, current: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let mut entries: Vec<_> = fs::read_dir(current)
            .unwrap_or_else(|error| panic!("read_dir {}: {error}", current.display()))
            .map(|entry| entry.expect("dir entry").path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let relative = path
                    .strip_prefix(root)
                    .expect("strip root")
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(relative, fs::read(&path).expect("read tree file"));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn tree_digest(root: &Path) -> BTreeMap<String, String> {
    read_tree(root)
        .into_iter()
        .map(|(path, bytes)| (path, sha256_hex(&bytes)))
        .collect()
}

fn copy_dir_recursive(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).expect("create copy destination");
    for entry in fs::read_dir(source).expect("read source dir") {
        let entry = entry.expect("entry");
        let path = entry.path();
        let target = destination.join(entry.file_name());
        if path.is_dir() {
            copy_dir_recursive(&path, &target);
        } else {
            fs::copy(&path, &target)
                .unwrap_or_else(|error| panic!("copy {}: {error}", path.display()));
        }
    }
}

struct SmallFixture {
    _temp: tempfile::TempDir,
    workspace: PathBuf,
    data: PathBuf,
    folder: String,
    project_id: String,
    v1_id: String,
    asset_id: String,
}

fn create_small_v1(
    env: &[(&str, String)],
    caption: &str,
) -> SmallFixture {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("工作区 导出 #1 100%");
    let data = temp.path().join("data");
    fs::create_dir_all(&workspace).expect("workspace");
    let source = temp.path().join("source.mp4");
    make_av(&source, 2);
    let mut client = McpClient::spawn(&data, env);
    client.initialize();
    let folder = folder_arg(&workspace);
    let opened = expect_ok(client.project_task(&folder, "open", None, false), "open");
    let project_id = opened["project"]["id"].as_str().expect("project id").to_string();
    fs::copy(&source, workspace.join("clip.mp4")).expect("copy clip");
    let imported = expect_ok(
        client.project_task(
            &folder,
            "import",
            Some(json!({"kind": "video", "path": "clip.mp4"})),
            false,
        ),
        "import",
    );
    assert_eq!(imported["result"]["alias"], json!("a1"));
    let asset_id = imported["result"]["asset_id"]
        .as_str()
        .expect("asset id")
        .to_string();
    let created = client.project_task(
        &folder,
        "apply_edit",
        Some(json!({
            "project_id": project_id,
            "request_id": "small-v1",
            "expected_revision": null,
            "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 25}],
            "caption_ops": [{"op": "add", "start_frame": 0, "end_frame": 10, "text": caption}],
            "proof": "none",
            "compact": true
        })),
        false,
    );
    let payload = created.1;
    let commit = if created.0 {
        assert_eq!(payload["error"]["code"], json!("preview_failed"), "unexpected edit error: {payload}");
        payload["commit"].clone()
    } else {
        payload["commit"].clone()
    };
    assert_eq!(commit["committed"], json!(true));
    assert_eq!(commit["revision_number"], json!(1));
    let v1_id = commit["revision_id"].as_str().expect("v1 id").to_string();
    let (status, stdout, stderr) = client.finish();
    assert!(status.success(), "setup server failed: {stderr}");
    assert!(stderr.is_empty(), "setup stderr: {stderr}");
    assert!(!stdout.trim().is_empty());
    SmallFixture {
        _temp: temp,
        workspace,
        data,
        folder,
        project_id,
        v1_id,
        asset_id,
    }
}

fn run_verify_fcpxml(fcpxml: &Path, expected: bool, report_path: &Path) -> (i32, Value) {
    let root = repo();
    let script = root.join("scripts/verify_fcpxml.py");
    let expected_path = root.join("tests/fixtures/handoff/v1/expected.json");
    let mut command = Command::new("python3");
    command.arg(&script).arg(fcpxml);
    if expected {
        command.arg("--expected").arg(&expected_path);
    } else {
        command.arg("--no-expected");
    }
    command.arg("--report").arg(report_path).current_dir(&root);
    let output = command.output().expect("run verify_fcpxml.py");
    let code = output.status.code().unwrap_or(-1);
    let verdict: Value = serde_json::from_slice(
        &fs::read(report_path).expect("read verify report JSON"),
    )
    .expect("parse verify report JSON");
    (code, verdict)
}

fn assert_t01_package_verify(root: &Path, report_path: &Path) {
    let (code, verdict) = run_verify_fcpxml(
        &root.join(DELIVERY_FCPXML_RELATIVE_PATH),
        true,
        report_path,
    );
    assert!(verdict["xml_syntax"]["ok"].as_bool().unwrap(), "xml syntax: {verdict}");
    assert!(verdict["structure"]["ok"].as_bool().unwrap(), "structure: {verdict}");
    assert!(verdict["resources"]["ok"].as_bool().unwrap(), "resources: {verdict}");
    assert!(verdict["structure"]["version"]["ok"].as_bool().unwrap());
    assert!(verdict["structure"]["format"]["ok"].as_bool().unwrap());
    assert!(verdict["structure"]["hierarchy"]["ok"].as_bool().unwrap());
    for media_ref in verdict["media_refs"].as_array().unwrap() {
        assert_eq!(media_ref["exists"], true, "media ref missing: {media_ref}");
        assert_eq!(media_ref["ok"], true, "media ref invalid: {media_ref}");
    }
    let reference = &verdict["reference"];
    assert_eq!(reference["available"], json!(true));
    let checks = &reference["checks"];
    assert_eq!(checks["main_track"]["matched"], json!(4), "main track: {checks}");
    assert_eq!(checks["main_track"]["total"], json!(4));
    assert_eq!(checks["overlay"]["ok"], json!(true), "overlay: {checks}");
    assert_eq!(checks["overlay"]["unexpected_count"], json!(0));
    assert_eq!(checks["captions"]["matched"], json!(2), "captions: {checks}");
    assert_eq!(checks["captions"]["total"], json!(2));
    for cap in checks["captions"]["items"].as_array().unwrap() {
        assert_eq!(cap["ok"], json!(true), "caption mismatch: {cap}");
    }
    assert_eq!(checks["audio"]["ok"], json!(true), "music cue: {checks}");
    assert_eq!(checks["audio"]["unexpected_count"], json!(0));
    assert_eq!(checks["markers"]["expected"], json!(3));
    assert_eq!(checks["markers"]["actual"], json!(0));
    assert_eq!(checks["markers"]["ok"], json!(false));
    assert_eq!(checks["sequence_duration"]["ok"], json!(true));
    let findings = reference["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 3, "expected only three marker_missing findings: {findings:?}");
    let mut ids = BTreeSet::new();
    for finding in findings {
        assert_eq!(finding["kind"], json!("marker_missing"));
        ids.insert(finding["id"].as_str().unwrap().to_string());
    }
    assert_eq!(
        ids.into_iter().collect::<Vec<_>>(),
        vec!["m1".to_string(), "m2".to_string(), "m3".to_string()]
    );
    let dtd = verdict["dtd"]["status"].as_str().unwrap();
    match dtd {
        "missing" => {
            assert_eq!(code, 1, "DTD missing must exit 1: {verdict}");
            assert!(verdict["summary"]["hard_errors"].as_u64().unwrap() >= 1);
        }
        "passed" => assert_eq!(code, 3, "DTD passed with 3 markers must exit 3: {verdict}"),
        other => panic!("unexpected DTD status {other}: {verdict}"),
    }
}

#[test]
fn t01_like_stdio_timeline_package_delivery_xml_srt_relocation_and_protection() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("工作区 打包 #1 100%");
    let data = temp.path().join("data");
    fs::create_dir_all(&workspace).expect("workspace");
    let source_dir = temp.path().join("sources");
    fs::create_dir_all(&source_dir).expect("sources");

    // Synthetic 60s / 1500-frame 25fps media matching the T01 source ranges.
    let a_source = source_dir.join("A.mp4");
    make_av(&a_source, 60);
    let b_source = source_dir.join("B.mp4");
    fs::copy(&a_source, &b_source).expect("copy B");
    let m_source = source_dir.join("M.wav");
    make_wav(&m_source, 60);

    let ffmpeg_wrapper = preview_failing_ffmpeg(temp.path());
    let env = vec![("FFMPEG", ffmpeg_wrapper.to_string_lossy().to_string())];
    let mut client = McpClient::spawn(&data, &env);
    let init = client.initialize();
    assert!(init["result"]["instructions"].as_str().unwrap().contains("export format=package"));
    let folder = folder_arg(&workspace);
    let opened = expect_ok(client.project_task(&folder, "open", None, false), "open empty workspace");
    let project_id = opened["project"]["id"].as_str().expect("project id").to_string();
    let _project_uuid = Uuid::parse_str(&project_id).expect("project uuid");

    fs::copy(&a_source, workspace.join("A.mp4")).expect("copy A");
    fs::copy(&b_source, workspace.join("B.mp4")).expect("copy B");
    fs::copy(&m_source, workspace.join("M.wav")).expect("copy M");
    let imported_a = expect_ok(
        client.project_task(
            &folder,
            "import",
            Some(json!({"kind": "video", "path": "A.mp4", "name": "A.mov"})),
            false,
        ),
        "import A",
    );
    assert_eq!(imported_a["result"]["alias"], json!("a1"));
    let imported_b = expect_ok(
        client.project_task(
            &folder,
            "import",
            Some(json!({"kind": "video", "path": "B.mp4", "name": "B.mov"})),
            false,
        ),
        "import B",
    );
    assert_eq!(imported_b["result"]["alias"], json!("a2"));
    let imported_m = expect_ok(
        client.project_task(
            &folder,
            "import",
            Some(json!({"kind": "sound", "path": "M.wav", "name": "M.wav"})),
            false,
        ),
        "import M",
    );
    assert_eq!(imported_m["result"]["alias"], json!("s1"));

    // Build the T01-equivalent multi-track timeline through the real MCP edit
    // transaction (no copied T01-C project data).
    let v1_reply = client.project_task(
        &folder,
        "apply_edit",
        Some(json!({
            "project_id": project_id,
            "request_id": "d02-t01-v1",
            "expected_revision": null,
            "operations": [
                {"op": "append", "asset_id": "a1", "in_frame": 50, "out_frame": 550},
                {"op": "append", "asset_id": "a2", "in_frame": 100, "out_frame": 475},
                {"op": "append", "asset_id": "a1", "in_frame": 650, "out_frame": 1150},
                {"op": "append", "asset_id": "a2", "in_frame": 600, "out_frame": 1100}
            ],
            "canvas": "16:9",
            "overlays": [{
                "source": {"kind": "asset", "id": "a2", "in_frame": 1125},
                "start_frame": 800,
                "end_frame": 950,
                "track": 1,
                "mode": "pip",
                "gain_db": -96.0
            }],
            "captions": [
                {"start_frame": 100, "end_frame": 175, "text": "今天讲三个问题"},
                {"start_frame": 850, "end_frame": 925, "text": "打开设置，选择导出"}
            ],
            "cue_ops": [{
                "op": "add",
                "sound_id": "s1",
                "role": "music",
                "at_ms": 10000,
                "duration_ms": 60000,
                "gain_db": -12.0
            }],
            "proof": "none",
            "compact": true
        })),
        false,
    );
    let payload = v1_reply.1;
    let commit = if v1_reply.0 {
        assert_eq!(payload["error"]["code"], json!("preview_failed"), "v1 edit error: {payload}");
        payload["commit"].clone()
    } else {
        payload["commit"].clone()
    };
    assert_eq!(commit["committed"], json!(true), "v1 commit: {commit}");
    assert_eq!(commit["revision_number"], json!(1));
    assert_eq!(commit["preview_state"], json!("failed"));
    let v1_id = commit["revision_id"].as_str().expect("v1 id").to_string();
    let manifest_v1 = manifest_value(&data, &project_id);
    assert_eq!(manifest_v1["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(manifest_v1["current"], json!(v1_id));
    assert_eq!(manifest_v1["revisions"][0]["frames"], json!(1875));
    assert_eq!(manifest_v1["revisions"][0]["width"], json!(1920));
    assert_eq!(manifest_v1["revisions"][0]["height"], json!(1080));
    assert_eq!(manifest_v1["revisions"][0]["clips"].as_array().unwrap().len(), 4);
    assert_eq!(manifest_v1["revisions"][0]["overlays"].as_array().unwrap().len(), 1);
    assert_eq!(manifest_v1["revisions"][0]["captions"].as_array().unwrap().len(), 2);
    assert_eq!(manifest_v1["revisions"][0]["mix"]["cues"].as_array().unwrap().len(), 1);
    assert_eq!(manifest_v1["previews"][&v1_id]["state"], json!("failed"));
    let preview_path = data
        .join("projects")
        .join(&project_id)
        .join("revisions")
        .join(&v1_id)
        .join("preview.mp4");
    assert!(!preview_path.exists(), "failed preview must not leave playable file");

    // Move current to v2 (different fixed revision) before package delivery.
    let v2_reply = client.project_task(
        &folder,
        "apply_edit",
        Some(json!({
            "project_id": project_id,
            "request_id": "d02-t01-v2",
            "expected_revision": v1_id,
            "caption_ops": [{"op": "patch", "id": "cap1", "text": "第二版字幕"}],
            "proof": "none",
            "compact": true
        })),
        false,
    );
    let payload = v2_reply.1;
    let v2_commit = if v2_reply.0 {
        assert_eq!(payload["error"]["code"], json!("preview_failed"), "v2 edit error: {payload}");
        payload["commit"].clone()
    } else {
        payload["commit"].clone()
    };
    assert_eq!(v2_commit["revision_number"], json!(2));
    let v2_id = v2_commit["revision_id"].as_str().expect("v2 id").to_string();
    let manifest_before_package = fs::read(manifest_path(&data, &project_id)).unwrap();
    let manifest_v2 = manifest_value(&data, &project_id);
    assert_eq!(manifest_v2["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(manifest_v2["current"], json!(v2_id));

    // Deliver fixed v1 as a package through the real MCP stdio server while
    // current is v2, into a path with Chinese/spaces/#/%.
    let package_relative = "导出 包 #1 100%/交付 v1";
    let exported = expect_ok(
        client.project_task(
            &folder,
            "export",
            Some(json!({
                "format": "package",
                "version": "v1",
                "project_id": project_id,
                "path": package_relative
            })),
            false,
        ),
        "package export v1",
    );
    assert_eq!(exported["action"], json!("export"));
    assert_eq!(exported["project"]["version_count"], json!(2));
    assert_eq!(exported["project"]["current_revision"]["number"], json!(2));
    let result = exported["result"].clone();
    assert_eq!(result["format"], json!("package"));
    assert_eq!(result["version"]["id"], json!(v1_id));
    assert_eq!(result["version"]["number"], json!(1));
    assert_eq!(result["relative_path"], json!(package_relative));
    assert_eq!(result["published"], json!(true));
    assert_eq!(result["reused_existing"], json!(false));
    let package_root = PathBuf::from(result["path"].as_str().expect("package path"));
    assert_eq!(package_root, workspace.canonicalize().unwrap().join(package_relative));
    assert!(package_root.is_dir());
    assert_eq!(
        result["package"]["schema"],
        json!("cutline.export.package.v1")
    );
    let paths = &result["package"]["paths"];
    for (key, relative) in [
        ("manifest", "manifest.json"),
        ("fcpxml", "exports/handoff.fcpxml"),
        ("srt", "exports/handoff.srt"),
        ("version_info", "compatibility/version.json"),
        ("compatibility_report", "compatibility/compatibility-report.json"),
        ("reconnect_report", "compatibility/reconnect-report.json"),
        ("publish_report", "compatibility/publish-report.json"),
    ] {
        assert_eq!(paths[key], json!(relative), "package path key {key}");
        assert!(
            package_root.join(relative).is_file(),
            "missing package file {relative}"
        );
    }
    assert!(package_root.join("compatibility/compatibility-report.txt").is_file());
    assert!(package_root.join("compatibility/reconnect-report.txt").is_file());
    assert!(package_root.join("compatibility/publish-report.txt").is_file());

    // Media reporting includes actual packaged files and hashes.
    let media = result["package"]["media"].as_array().expect("media array");
    assert_eq!(media.len(), 3, "expected three packaged media entries: {media:?}");
    let mut media_names = BTreeSet::new();
    for entry in media {
        let relative = entry["relative_path"].as_str().expect("media relative path");
        let media_path = package_root.join(relative);
        assert!(media_path.is_file(), "media missing: {}", media_path.display());
        assert_eq!(PathBuf::from(entry["path"].as_str().unwrap()), media_path);
        let bytes = fs::read(&media_path).expect("read packaged media");
        assert_eq!(entry["size_bytes"], json!(bytes.len()));
        assert_eq!(entry["sha256"], json!(sha256_hex(&bytes)));
        media_names.insert(entry["logical_name"].as_str().unwrap().to_string());
    }
    assert!(media_names.contains("A.mov"));
    assert!(media_names.contains("B.mov"));
    assert!(media_names.contains("M.wav"));

    // Warnings and target-software steps are explicit and honest.
    let warnings = result["package"]["warnings"].as_array().expect("warnings");
    let warnings_text = warnings
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(warnings_text.contains("marker") || warnings_text.contains("同步 marker"));
    assert!(warnings_text.contains("DTD") || warnings_text.contains("dtd"));
    assert!(warnings_text.contains("relink") || warnings_text.contains("搬移"));
    let steps = result["package"]["steps"].as_array().expect("steps");
    let steps_text = steps
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(steps_text.contains("Final Cut Pro"));
    assert!(steps_text.contains("exports/handoff.fcpxml"));
    assert!(steps_text.contains("exports/handoff.srt"));
    assert!(steps_text.contains(".prproj"));
    assert!(steps_text.contains("不是 .prproj"));
    assert!(steps_text.contains("MP4"));
    assert!(steps_text.contains("只复制"));
    assert!(steps_text.contains("relink"));
    assert_eq!(result["package"]["compatibility"]["file_layer_only"], json!(true));
    assert_eq!(
        result["package"]["compatibility"]["real_final_cut_pro_verified"],
        json!(false)
    );
    assert_eq!(result["package"]["compatibility"]["dtd"]["checked"], json!(false));
    assert_eq!(
        result["package"]["compatibility"]["markers"]["xml_markers_emitted"],
        json!(0)
    );
    let targets = result["package"]["targets"].as_array().expect("targets");
    let fcp = targets.iter().find(|t| t["target"] == json!("final_cut_pro")).unwrap();
    assert_eq!(fcp["support"], json!("supported_file_only"));
    assert_eq!(fcp["reopen"], json!("unverified"));
    let premiere = targets.iter().find(|t| t["target"] == json!("premiere_pro")).unwrap();
    assert_eq!(premiere["support"], json!("manual_only"));
    let premiere_unsupported = premiere["unsupported"].to_string();
    assert!(premiere_unsupported.contains(".prproj"));
    let capcut = targets.iter().find(|t| t["target"] == json!("capcut")).unwrap();
    assert_eq!(capcut["support"], json!("unsupported"));

    // Package reports and fixed identity match v1, not current v2.
    let version_info: Value = serde_json::from_slice(
        &fs::read(package_root.join(DELIVERY_VERSION_INFO_RELATIVE_PATH)).unwrap(),
    )
    .unwrap();
    assert_eq!(version_info["project_id"], json!(project_id));
    assert_eq!(version_info["revision_id"], json!(v1_id));
    assert_eq!(version_info["revision_number"], json!(1));
    assert_eq!(version_info["sequence"]["frames"], json!(1875));
    let compatibility: Value = serde_json::from_slice(
        &fs::read(package_root.join(DELIVERY_COMPATIBILITY_DETAIL_JSON)).unwrap(),
    )
    .unwrap();
    assert_eq!(compatibility["revision_id"], json!(v1_id));
    assert_eq!(compatibility["revision_number"], json!(1));
    assert_eq!(compatibility["file_layer_only"], json!(true));
    assert_eq!(compatibility["real_final_cut_pro_verified"], json!(false));
    assert_eq!(compatibility["dtd"]["checked"], json!(false));
    assert_eq!(compatibility["markers"]["model_supports_markers"], json!(false));
    assert_eq!(compatibility["markers"]["xml_markers_emitted"], json!(0));
    let publish_report: Value = serde_json::from_slice(
        &fs::read(package_root.join(DELIVERY_PUBLISH_REPORT_JSON)).unwrap(),
    )
    .unwrap();
    assert_eq!(publish_report["published"], json!(true));
    assert_eq!(publish_report["project_id"], json!(project_id));
    assert_eq!(publish_report["revision_id"], json!(v1_id));
    let manifest: Value = serde_json::from_slice(
        &fs::read(package_root.join(DELIVERY_MANIFEST_FILENAME)).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["project_id"], json!(project_id));
    assert_eq!(manifest["revision_id"], json!(v1_id));
    assert_eq!(manifest["entries"].as_array().unwrap().len(), 3);

    // SRT content: exact UTF-8 cues and no v2 caption text.
    let srt_text = fs::read_to_string(package_root.join(DELIVERY_SRT_RELATIVE_PATH)).unwrap();
    assert!(srt_text.contains("00:00:04,000 --> 00:00:07,000"));
    assert!(srt_text.contains("今天讲三个问题"));
    assert!(srt_text.contains("00:00:34,000 --> 00:00:37,000"));
    assert!(srt_text.contains("打开设置，选择导出"));
    assert!(!srt_text.contains("第二版字幕"), "v2 caption leaked into v1 SRT: {srt_text}");

    // FCPXML semantic checks + independent verifier against T01 expected.
    let fcpxml_text =
        fs::read_to_string(package_root.join(DELIVERY_FCPXML_RELATIVE_PATH)).unwrap();
    assert!(fcpxml_text.contains("<fcpxml version=\"1.10\""));
    assert!(fcpxml_text.contains("width=\"1920\" height=\"1080\""));
    assert!(fcpxml_text.contains("frameDuration=\"1/25s\""));
    assert!(fcpxml_text.contains("duration=\"1875/25s\""));
    assert!(fcpxml_text.contains("今天讲三个问题"));
    assert!(fcpxml_text.contains("打开设置，选择导出"));
    assert!(fcpxml_text.contains("adjust-volume"));
    assert!(fcpxml_text.contains("-12.0dB"));
    assert!(!fcpxml_text.contains("第二版字幕"), "v2 caption leaked into v1 XML");
    let report_path = temp.path().join("t01-package-verify.json");
    assert_t01_package_verify(&package_root, &report_path);

    // Package contains no preview/MP4, no internal staging/attempt artifacts,
    // and project state/current/manifest bytes remain unchanged.
    let package_tree = read_tree(&package_root);
    assert!(package_tree.keys().all(|path| !path.ends_with("preview.mp4")));
    assert!(package_tree.keys().all(|path| !path.contains(".staging-")));
    assert!(package_tree.keys().all(|path| !path.contains(".backup-delivery-")));
    assert!(package_tree.keys().all(|path| !path.contains(".export-attempt-")));
    assert_eq!(
        fs::read(manifest_path(&data, &project_id)).unwrap(),
        manifest_before_package,
        "package export must not modify project.json"
    );
    assert_eq!(manifest_value(&data, &project_id)["current"], json!(v2_id));
    assert_eq!(
        manifest_value(&data, &project_id)["revisions"].as_array().unwrap().len(),
        2
    );
    assert!(!preview_path.exists(), "package export must not render preview");
    // Original workspace source files remain byte-identical.
    assert_eq!(fs::read(workspace.join("A.mp4")).unwrap(), fs::read(&a_source).unwrap());
    assert_eq!(fs::read(workspace.join("B.mp4")).unwrap(), fs::read(&b_source).unwrap());
    assert_eq!(fs::read(workspace.join("M.wav")).unwrap(), fs::read(&m_source).unwrap());

    // Single-file exports and read-only export_timeline remain available and
    // refer to fixed v1.
    let timeline_srt = expect_ok(
        client.tool(
            "export_timeline",
            json!({"folder": folder, "format": "srt", "version": "v1"}),
        ),
        "export_timeline srt",
    );
    assert_eq!(timeline_srt["content"], json!(srt_text));
    let timeline_xml = expect_ok(
        client.tool(
            "export_timeline",
            json!({"folder": folder, "format": "fcpxml", "version": "v1"}),
        ),
        "export_timeline fcpxml",
    );
    assert!(timeline_xml["content"].as_str().unwrap().contains("今天讲三个问题"));
    assert!(!timeline_xml["content"].as_str().unwrap().contains("第二版字幕"));
    let single_srt_relative = "单文件 输出/字幕 v1.srt";
    let single_srt = expect_ok(
        client.project_task(
            &folder,
            "export",
            Some(json!({"format": "srt", "version": "v1", "path": single_srt_relative})),
            false,
        ),
        "single-file srt export",
    );
    assert_eq!(single_srt["result"]["version"]["id"], json!(v1_id));
    assert_eq!(
        fs::read_to_string(workspace.join(single_srt_relative)).unwrap(),
        srt_text
    );
    let single_fcpxml_relative = "单文件 输出/时间线 v1.fcpxml";
    let single_fcpxml = expect_ok(
        client.project_task(
            &folder,
            "export",
            Some(json!({"format": "fcpxml", "version": "v1", "path": single_fcpxml_relative})),
            false,
        ),
        "single-file fcpxml export",
    );
    assert_eq!(single_fcpxml["result"]["version"]["id"], json!(v1_id));
    assert!(fs::read_to_string(workspace.join(single_fcpxml_relative))
        .unwrap()
        .contains("今天讲三个问题"));
    let mp4_relative = "单文件 输出/成片 v1.mp4";
    let mp4_error = expect_error(
        client.project_task(
            &folder,
            "export",
            Some(json!({"format": "mp4", "version": "v1", "path": mp4_relative})),
            false,
        ),
        "preview_failed",
        "single-file mp4 without playable preview",
    );
    assert_eq!(mp4_error["error"]["retryable"], json!(true));
    assert!(!workspace.join(mp4_relative).exists());

    // Resend the exact package request (and with overwrite=true) must reuse the
    // pristine package without creating/rewriting files.
    let original_digest = tree_digest(&package_root);
    for overwrite in [false, true] {
        let mut input = json!({"format": "package", "version": "v1", "project_id": project_id, "path": package_relative});
        if overwrite {
            input["overwrite"] = json!(true);
        }
        let resend = expect_ok(
            client.project_task(&folder, "export", Some(input), false),
            "resend package",
        );
        assert_eq!(resend["result"]["reused_existing"], json!(true));
        assert_eq!(resend["result"]["published"], json!(false));
        assert_eq!(resend["result"]["version"]["id"], json!(v1_id));
        assert_eq!(resend["result"]["path"], json!(package_root));
        assert_eq!(tree_digest(&package_root), original_digest, "resend must not touch files");
    }

    // Concurrent same fixed-version/path submissions serialize and produce one
    // publish plus one reuse (no duplicate directory, no partial artifacts).
    let race_relative = "导出 包 #1 100%/并发同一版";
    let id1 = client.next_id;
    let id2 = id1 + 1;
    client.next_id += 2;
    for id in [id1, id2] {
        client.send_value(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": "project_task",
                "arguments": {
                    "folder": folder,
                    "action": "export",
                    "input": {"format": "package", "version": "v1", "project_id": project_id, "path": race_relative}
                }
            }
        }));
    }
    let mut race_replies = BTreeMap::new();
    for _ in 0..2 {
        let line = client.lines.recv_timeout(WAIT_DEADLINE).expect("race response");
        let response: Value = serde_json::from_str(&line).expect("race JSON");
        let id = response["id"].as_u64().expect("race id");
        let text = response["result"]["content"][0]["text"].as_str().expect("race text");
        let payload: Value = serde_json::from_str(text).expect("race payload JSON");
        assert_eq!(response["result"]["isError"], json!(false), "race error: {payload}");
        race_replies.insert(id, payload);
    }
    let race_1 = &race_replies[&id1];
    let race_2 = &race_replies[&id2];
    let published_flags = [
        race_1["result"]["published"].as_bool().unwrap(),
        race_2["result"]["published"].as_bool().unwrap(),
    ];
    assert_eq!(published_flags.iter().filter(|flag| **flag).count(), 1);
    assert_eq!(
        race_1["result"]["reused_existing"].as_bool().unwrap() as u8
            + race_2["result"]["reused_existing"].as_bool().unwrap() as u8,
        1
    );
    let race_root = workspace.canonicalize().unwrap().join(race_relative);
    assert!(validate_delivery_package_references(&race_root).portable_after_relocation);
    assert!(!workspace.join("导出 包 #1 100%/.staging-delivery-race").exists());

    // Relocation on a removable copy: old refs point at original root, moved
    // package is non-portable until relink, relink rewrites refs and reports.
    let moved = temp.path().join("搬移 副本 #1");
    copy_dir_recursive(&package_root, &moved);
    let original_root_canon = fs::canonicalize(&package_root).unwrap();
    let old_refs = extract_fcpxml_media_refs(&fcpxml_text);
    assert_eq!(old_refs.len(), 3);
    let mut old_paths = BTreeSet::new();
    for reference in &old_refs {
        let decoded = decode_delivery_file_uri(&reference.src).expect("decode old ref");
        let path = fs::canonicalize(PathBuf::from(decoded.path)).expect("old ref exists before move");
        assert!(path.starts_with(&original_root_canon));
        old_paths.insert(path);
    }
    assert_eq!(old_paths.len(), 3);
    let before_relink_validate = validate_delivery_package_references(&moved);
    assert_eq!(before_relink_validate.portable_after_relocation, json!(false));
    assert_eq!(before_relink_validate.all_xml_references_resolved, json!(false));
    assert!(!before_relink_validate.issues.is_empty());
    assert!(
        before_relink_validate
            .recovery_steps
            .iter()
            .any(|step| step.contains("relink"))
    );
    let moved_xml_before = fs::read_to_string(moved.join(DELIVERY_FCPXML_RELATIVE_PATH)).unwrap();
    for old_ref in &old_refs {
        assert!(
            moved_xml_before.contains(&old_ref.src),
            "moved XML must still carry real old absolute reference {}",
            old_ref.src
        );
    }
    let moved_root_canon = fs::canonicalize(&moved).unwrap();
    let relink = relink_delivery_package_fcpxml(&moved).expect("relink moved package");
    assert!(relink.succeeded);
    assert!(relink.portable_after_relocation);
    assert_eq!(relink.relinked_references, 3);
    assert!(relink.wrote_fcpxml && relink.wrote_reports);
    let after_relink_validate = validate_delivery_package_references(&moved);
    assert!(after_relink_validate.portable_after_relocation);
    assert!(after_relink_validate.report_consistency_ok);
    assert!(after_relink_validate.issues.is_empty());
    let moved_xml_after = fs::read_to_string(moved.join(DELIVERY_FCPXML_RELATIVE_PATH)).unwrap();
    let new_refs = extract_fcpxml_media_refs(&moved_xml_after);
    assert_eq!(new_refs.len(), 3);
    for reference in &new_refs {
        let decoded = decode_delivery_file_uri(&reference.src).expect("decode new ref");
        let path = fs::canonicalize(PathBuf::from(decoded.path)).expect("new ref exists");
        assert!(
            path.starts_with(&moved_root_canon),
            "new ref {} must point into moved package",
            reference.src
        );
        assert!(path.is_file());
    }
    assert_eq!(
        fs::read_to_string(moved.join(DELIVERY_SRT_RELATIVE_PATH)).unwrap(),
        srt_text
    );
    assert!(moved.join("compatibility/relink-report.json").is_file());
    assert!(moved.join("compatibility/relink-report.txt").is_file());
    assert_eq!(tree_digest(&package_root), original_digest, "original package untouched by move/relink");
    println!(
        "D02 relocation refs old={:?} new={:?}",
        old_refs.iter().map(|r| r.src.clone()).collect::<Vec<_>>(),
        new_refs.iter().map(|r| r.src.clone()).collect::<Vec<_>>()
    );

    // Refinement protection: modifying the delivered package makes it
    // non-pristine; both default and overwrite packaging must refuse and keep
    // every byte unchanged.
    let refined_srt = package_root.join(DELIVERY_SRT_RELATIVE_PATH);
    let mut refined_bytes = fs::read(&refined_srt).unwrap();
    refined_bytes.extend_from_slice(b"\nREFINED-BY-USER\n");
    fs::write(&refined_srt, &refined_bytes).unwrap();
    let refined_digest = tree_digest(&package_root);
    for overwrite in [false, true] {
        let mut input = json!({"format": "package", "version": "v1", "project_id": project_id, "path": package_relative});
        if overwrite {
            input["overwrite"] = json!(true);
        }
        let conflict = expect_error(
            client.project_task(&folder, "export", Some(input), false),
            "output_conflict",
            "modified package must not be overwritten",
        );
        assert_eq!(conflict["error"]["retryable"], json!(false));
        assert_eq!(tree_digest(&package_root), refined_digest);
    }
    assert_eq!(fs::read(&refined_srt).unwrap(), refined_bytes);

    let (status, stdout, stderr) = client.finish();
    assert!(status.success(), "main server failed: {status}; stderr={stderr}");
    assert!(stderr.is_empty(), "main server stderr: {stderr}");
    assert!(!stdout.trim().is_empty());
}

#[test]
fn package_missing_media_failure_preserves_old_delivery_and_cleans_dirs() {
    let fx = create_small_v1(&[], "第一版字幕");
    let mut client = McpClient::spawn(&fx.data, &[]);
    client.initialize();

    // Publish valid v1 package first.
    let good_path = "cutline-exports/keep-v1";
    let first = expect_ok(
        client.project_task(
            &fx.folder,
            "export",
            Some(json!({
                "format": "package",
                "version": "v1",
                "project_id": fx.project_id,
                "path": good_path
            })),
            false,
        ),
        "initial package",
    );
    assert_eq!(first["result"]["version"]["id"], json!(fx.v1_id));
    let old_root = PathBuf::from(first["result"]["path"].as_str().unwrap());
    let old_digest = tree_digest(&old_root);
    assert!(validate_delivery_package_references(&old_root).portable_after_relocation);

    // Create v2 using the same asset, then remove the project's normalized
    // media file to force source_missing for v2 delivery.
    let v2 = expect_ok(
        client.project_task(
            &fx.folder,
            "apply_edit",
            Some(json!({
                "project_id": fx.project_id,
                "request_id": "missing-v2",
                "expected_revision": fx.v1_id,
                "operations": [{"op": "remove_range", "start_frame": 5, "end_frame": 10}],
                "proof": "none",
                "compact": true
            })),
            false,
        ),
        "v2 edit",
    );
    assert_eq!(v2["commit"]["revision_number"], json!(2));
    let normalized_media = fx
        .data
        .join("projects")
        .join(&fx.project_id)
        .join("media")
        .join(format!("{}.mp4", fx.asset_id));
    assert!(normalized_media.is_file(), "normalized media missing: {}", normalized_media.display());
    fs::remove_file(&normalized_media).expect("remove normalized media");
    let manifest_before = fs::read(manifest_path(&fx.data, &fx.project_id)).unwrap();
    let workspace_tree_before = tree_digest(&fx.workspace);

    // New path with missing parents: source_missing, no target/parent/temp
    // left behind, old package and project untouched.
    let missing_new = "新建父目录/嵌套/missing-v2";
    let error = expect_error(
        client.project_task(
            &fx.folder,
            "export",
            Some(json!({
                "format": "package",
                "version": "v2",
                "project_id": fx.project_id,
                "path": missing_new
            })),
            false,
        ),
        "source_missing",
        "missing media new package",
    );
    assert_eq!(error["error"]["retryable"], json!(true));
    assert!(error["error"]["details"]["manual_recovery"].is_array());
    assert!(!fx.workspace.join("新建父目录").exists(), "failed export left parent dirs");
    assert!(!fx.workspace.join("新建父目录/嵌套/missing-v2").exists());
    assert_eq!(tree_digest(&old_root), old_digest);
    assert_eq!(fs::read(manifest_path(&fx.data, &fx.project_id)).unwrap(), manifest_before);
    assert_eq!(tree_digest(&fx.workspace), workspace_tree_before);

    // Explicit overwrite of same-project old package with missing v2 sources
    // must fail and keep old package complete/usable.
    let replace_error = expect_error(
        client.project_task(
            &fx.folder,
            "export",
            Some(json!({
                "format": "package",
                "version": "v2",
                "project_id": fx.project_id,
                "path": good_path,
                "overwrite": true
            })),
            false,
        ),
        "source_missing",
        "missing media replacement",
    );
    assert_eq!(replace_error["error"]["retryable"], json!(true));
    assert_eq!(tree_digest(&old_root), old_digest, "failed replacement modified old package");
    let validation = validate_delivery_package_references(&old_root);
    assert!(validation.portable_after_relocation);
    assert!(validation.report_consistency_ok);
    assert_eq!(fs::read(manifest_path(&fx.data, &fx.project_id)).unwrap(), manifest_before);
    let parent_entries: Vec<String> = fs::read_dir(fx.workspace.join("cutline-exports"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        parent_entries
            .iter()
            .all(|name| !name.contains(".staging-delivery-") && !name.contains(".backup-delivery-")),
        "staging/backup leftovers: {parent_entries:?}"
    );
    // Old package can still be re-served/validated while v2 sources remain missing.
    let resend_old = expect_ok(
        client.project_task(
            &fx.folder,
            "export",
            Some(json!({
                "format": "package",
                "version": "v1",
                "project_id": fx.project_id,
                "path": good_path
            })),
            false,
        ),
        "resend valid old package with missing current media",
    );
    assert_eq!(resend_old["result"]["reused_existing"], json!(true));
    assert_eq!(tree_digest(&old_root), old_digest);

    let (status, stdout, stderr) = client.finish();
    assert!(status.success(), "server failed: {stderr}");
    assert!(stderr.is_empty(), "stderr: {stderr}");
    assert!(!stdout.trim().is_empty());
}

#[test]
fn package_pure_project_without_preview_never_calls_ffmpeg_or_worker() {
    let temp = tempfile::tempdir().expect("tempdir");
    let wrapper = preview_failing_ffmpeg(temp.path());
    let fx = create_small_v1(
        &[("FFMPEG", wrapper.to_string_lossy().to_string())],
        "无预览纯工程字幕",
    );
    let preview_path = fx
        .data
        .join("projects")
        .join(&fx.project_id)
        .join("revisions")
        .join(&fx.v1_id)
        .join("preview.mp4");
    assert!(!preview_path.exists());
    assert_eq!(
        manifest_value(&fx.data, &fx.project_id)["previews"][&fx.v1_id]["state"],
        json!("failed")
    );
    let manifest_before = fs::read(manifest_path(&fx.data, &fx.project_id)).unwrap();
    let log_path = temp.path().join("tool-calls.log");
    let logger_env = [
        ("FFMPEG", logging_tool(temp.path(), "ffmpeg", &log_path).to_string_lossy().to_string()),
        ("FFPROBE", logging_tool(temp.path(), "ffprobe", &log_path).to_string_lossy().to_string()),
        ("FILMCRAFT_CLI", logging_tool(temp.path(), "filmcraft", &log_path).to_string_lossy().to_string()),
    ];
    let env_refs: Vec<(&str, String)> =
        logger_env.iter().map(|(key, value)| (*key, value.clone())).collect();
    let mut client = McpClient::spawn(&fx.data, &env_refs);
    client.initialize();

    let relative = "纯工程/无预览包";
    let exported = expect_ok(
        client.project_task(
            &fx.folder,
            "export",
            Some(json!({
                "format": "package",
                "version": "v1",
                "project_id": fx.project_id,
                "path": relative
            })),
            false,
        ),
        "pure-project package without preview",
    );
    let root = PathBuf::from(exported["result"]["path"].as_str().unwrap());
    assert!(root.join(DELIVERY_FCPXML_RELATIVE_PATH).is_file());
    assert!(root.join(DELIVERY_SRT_RELATIVE_PATH).is_file());
    assert!(root.join(DELIVERY_MANIFEST_FILENAME).is_file());
    let tree = read_tree(&root);
    assert!(tree.keys().all(|path| !path.ends_with("preview.mp4")));
    assert_eq!(exported["result"]["published"], json!(true));
    assert_eq!(exported["result"]["reused_existing"], json!(false));
    // Pure project export did not render or remove the persisted failed state.
    assert!(!preview_path.exists());
    assert_eq!(
        manifest_value(&fx.data, &fx.project_id)["previews"][&fx.v1_id]["state"],
        json!("failed")
    );
    assert_eq!(fs::read(manifest_path(&fx.data, &fx.project_id)).unwrap(), manifest_before);

    // Single-file SRT/FCPXML and read-only timeline exports still work without
    // preview; MP4 export correctly fails preview_failed without creating target.
    let single_srt = "纯工程/字幕.srt";
    let srt = expect_ok(
        client.project_task(
            &fx.folder,
            "export",
            Some(json!({"format": "srt", "version": "v1", "path": single_srt})),
            false,
        ),
        "single srt no preview",
    );
    assert_eq!(srt["result"]["version"]["id"], json!(fx.v1_id));
    assert_eq!(
        fs::read(&fx.workspace.join(single_srt)).unwrap(),
        tree[DELIVERY_SRT_RELATIVE_PATH]
    );
    let single_xml = "纯工程/时间线.fcpxml";
    let xml = expect_ok(
        client.project_task(
            &fx.folder,
            "export",
            Some(json!({"format": "fcpxml", "version": "v1", "path": single_xml})),
            false,
        ),
        "single fcpxml no preview",
    );
    assert_eq!(xml["result"]["version"]["id"], json!(fx.v1_id));
    assert!(fs::read_to_string(fx.workspace.join(single_xml))
        .unwrap()
        .contains("无预览纯工程字幕"));
    let mp4_error = expect_error(
        client.project_task(
            &fx.folder,
            "export",
            Some(json!({"format": "mp4", "version": "v1", "path": "纯工程/成片.mp4"})),
            false,
        ),
        "preview_failed",
        "mp4 no preview",
    );
    assert_eq!(mp4_error["error"]["retryable"], json!(true));
    assert!(!fx.workspace.join("纯工程/成片.mp4").exists());

    // No FFmpeg/FFprobe/FILMCRAFT_CLI invocation happened during pure delivery.
    assert!(
        !log_path.exists(),
        "pure-project package export invoked media tools: {}",
        fs::read_to_string(&log_path).unwrap_or_default()
    );
    let (status, stdout, stderr) = client.finish();
    assert!(status.success(), "server failed: {stderr}");
    assert!(stderr.is_empty(), "stderr: {stderr}");
    assert!(!stdout.trim().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_package_export_pins_current_revision_at_enqueue() {
    tokio::time::timeout(WAIT_DEADLINE, async {
        let fx = create_small_v1(&[], "固定版本字幕");
        let handler = ApplicationHandler::new(fx.data.clone());
        let prepared = handler
            .prepare_job(
                ToolCall::ProjectTask {
                    folder: fx.folder.clone(),
                    action: ProjectTaskAction::Export {
                        format: TaskExportFormat::Package,
                        version: "current".to_string(),
                        project_id: Some(Uuid::parse_str(&fx.project_id).unwrap()),
                        path: None,
                        overwrite: false,
                        operation_id: None,
                    },
                    job: false,
                },
                CancellationToken::new(),
            )
            .await
            .expect("prepare package export job");
        match &prepared {
            ToolCall::ProjectTask {
                action: ProjectTaskAction::Export { version, .. },
                ..
            } => assert_eq!(version, &fx.v1_id, "prepare_job must pin current to v1 UUID"),
            other => panic!("unexpected prepared call: {other:?}"),
        }

        // Move current to v2 through real MCP before allowing the prepared
        // queued package export to execute.
        let mut client = McpClient::spawn(&fx.data, &[]);
        client.initialize();
        let v2 = expect_ok(
            client.project_task(
                &fx.folder,
                "apply_edit",
                Some(json!({
                    "project_id": fx.project_id,
                    "request_id": "pin-current-v2",
                    "expected_revision": fx.v1_id,
                    "caption_ops": [{"op": "patch", "id": "cap1", "text": "后移版本字幕"}],
                    "proof": "none",
                    "compact": true
                })),
                false,
            ),
            "create v2",
        );
        assert_eq!(v2["commit"]["revision_number"], json!(2));
        let v2_id = v2["commit"]["revision_id"].as_str().unwrap().to_string();
        assert_eq!(manifest_value(&fx.data, &fx.project_id)["current"], json!(v2_id));
        let (status, _, stderr) = client.finish();
        assert!(status.success(), "v2 client failed: {stderr}");
        assert!(stderr.is_empty());

        let delivered = handler
            .call(prepared, CancellationToken::new())
            .await
            .expect("execute prepared package export");
        assert_eq!(delivered["ok"], json!(true));
        assert_eq!(delivered["result"]["format"], json!("package"));
        assert_eq!(delivered["result"]["version"]["id"], json!(fx.v1_id));
        assert_eq!(delivered["result"]["version"]["number"], json!(1));
        assert_eq!(
            delivered["result"]["relative_path"],
            json!("cutline-exports/cutline-v1-package")
        );
        let root = PathBuf::from(delivered["result"]["path"].as_str().unwrap());
        let srt = fs::read_to_string(root.join(DELIVERY_SRT_RELATIVE_PATH)).unwrap();
        assert!(srt.contains("固定版本字幕"));
        assert!(!srt.contains("后移版本字幕"));
        let fcpxml = fs::read_to_string(root.join(DELIVERY_FCPXML_RELATIVE_PATH)).unwrap();
        assert!(fcpxml.contains("固定版本字幕"));
        assert!(!fcpxml.contains("后移版本字幕"));
        let manifest = manifest_value(&fx.data, &fx.project_id);
        assert_eq!(manifest["current"], json!(v2_id));
        assert_eq!(manifest["revisions"].as_array().unwrap().len(), 2);
    })
    .await
    .expect("async package pin test deadline");
}

// In-process cancellation/authority test wrapper around the real handler.
struct PackageGateHandler {
    inner: std::sync::Arc<ApplicationHandler>,
    stage: PackageGateStage,
    entered: tokio::sync::mpsc::UnboundedSender<()>,
    published: tokio::sync::mpsc::UnboundedSender<()>,
    release: tokio::sync::watch::Receiver<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PackageGateStage {
    BeforePublish,
    AfterPublish,
}

impl ToolHandler for PackageGateHandler {
    fn call<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> ToolFuture<'a> {
        let inner = self.inner.clone();
        let entered = self.entered.clone();
        let published = self.published.clone();
        let mut release = self.release.clone();
        let stage = self.stage;
        Box::pin(async move {
            let is_package = matches!(
                &call,
                ToolCall::ProjectTask {
                    action: ProjectTaskAction::Export { format: TaskExportFormat::Package, .. },
                    job: false,
                    ..
                }
            );
            if !is_package {
                return inner.call(call, cancel).await;
            }
            match stage {
                PackageGateStage::BeforePublish => {
                    let _ = entered.send(());
                    cancel.cancelled().await;
                    let _ = release.has_changed();
                    Err(ToolError::cancelled())
                }
                PackageGateStage::AfterPublish => {
                    let result = inner.call(call, cancel.clone()).await;
                    if result.is_ok() {
                        let _ = published.send(());
                    }
                    // Keep the job running after durable publish until the
                    // test's cancel signal or explicit release arrives.
                    tokio::select! {
                        _ = cancel.cancelled() => {}
                        _ = async { let _ = release.wait_for(|value| *value).await; } => {}
                    }
                    result
                }
            }
        })
    }

    fn prepare_job<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> PrepareJobFuture<'a> {
        self.inner.prepare_job(call, cancel)
    }
}

struct InProcessClient {
    writer: tokio::io::DuplexStream,
    reader: tokio::io::BufReader<tokio::io::DuplexStream>,
}

impl InProcessClient {
    async fn send(&mut self, value: &Value) {
        use tokio::io::AsyncWriteExt as _;
        let mut line = serde_json::to_vec(value).unwrap();
        line.push(b'\n');
        self.writer.write_all(&line).await.unwrap();
        self.writer.flush().await.unwrap();
    }
    async fn recv(&mut self) -> Value {
        use tokio::io::AsyncBufReadExt as _;
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(20), self.reader.read_line(&mut line))
            .await
            .expect("timeout waiting in-process response")
            .expect("read line");
        assert!(read > 0, "unexpected EOF");
        serde_json::from_str(line.trim_end()).unwrap()
    }
    async fn rpc(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        let response = self.recv().await;
        assert_eq!(response["id"], json!(id));
        response
    }
    async fn tool(&mut self, id: u64, name: &str, arguments: Value) -> (bool, Value) {
        let response = self
            .rpc(id, "tools/call", json!({"name": name, "arguments": arguments}))
            .await;
        assert!(response.get("error").is_none(), "rpc error: {response}");
        let result = &response["result"];
        let is_error = result["isError"].as_bool().unwrap();
        let text = result["content"][0]["text"].as_str().unwrap();
        (is_error, serde_json::from_str(text).unwrap())
    }
    async fn project_task(
        &mut self,
        id: u64,
        folder: &str,
        action: &str,
        input: Option<Value>,
        job: bool,
    ) -> (bool, Value) {
        let mut args = json!({"folder": folder, "action": action});
        if let Some(input) = input {
            args["input"] = input;
        }
        if job {
            args["job"] = json!(true);
        }
        self.tool(id, "project_task", args).await
    }
}

async fn start_in_process(
    server: std::sync::Arc<McpServer>,
) -> (InProcessClient, tokio::task::JoinHandle<anyhow::Result<()>>) {
    let (client_writer, server_reader) = tokio::io::duplex(128 * 1024);
    let (server_writer, client_reader) = tokio::io::duplex(128 * 1024);
    let handle = tokio::spawn(async move { server.serve(server_reader, server_writer, false).await });
    let mut client = InProcessClient {
        writer: client_writer,
        reader: tokio::io::BufReader::new(client_reader),
    };
    let init = client
        .rpc(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "d02-cancel", "version": "0"}}),
        )
        .await;
    assert_eq!(init["result"]["serverInfo"]["name"], json!("cutline"));
    client
        .send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}))
        .await;
    (client, handle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn package_cancel_before_publish_is_truthful_and_after_publish_is_authoritative() {
    tokio::time::timeout(WAIT_DEADLINE, async {
        let fx = create_small_v1(&[], "取消测试字幕");

        // 1) Cancel while handler is gated BEFORE publish: cancelled, no dirs,
        // no version/package/ledger changes.
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let (published_tx, _) = tokio::sync::mpsc::unbounded_channel();
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let server = std::sync::Arc::new(McpServer::with_handler(std::sync::Arc::new(
            PackageGateHandler {
                inner: std::sync::Arc::new(ApplicationHandler::new(fx.data.clone())),
                stage: PackageGateStage::BeforePublish,
                entered: entered_tx,
                published: published_tx,
                release: release_rx,
            },
        )));
        let (mut client, handle) = start_in_process(server).await;
        let manifest_before = fs::read(manifest_path(&fx.data, &fx.project_id)).unwrap();
        let workspace_before = tree_digest(&fx.workspace);
        let (is_error, submitted) = client
            .project_task(
                2,
                &fx.folder,
                "export",
                Some(json!({
                    "format": "package",
                    "version": "v1",
                    "project_id": fx.project_id,
                    "path": "cancel-before/pkg"
                })),
                true,
            )
            .await;
        assert!(!is_error, "job submit failed: {submitted}");
        let job_id = submitted["job_id"].as_str().unwrap().to_string();
        tokio::time::timeout(Duration::from_secs(10), entered_rx.recv())
            .await
            .expect("timeout waiting package handler entry")
            .expect("entered message");
        let (is_error, cancelled) = client
            .tool(3, "job_cancel", json!({"job_id": job_id}))
            .await;
        assert!(!is_error, "job_cancel failed: {cancelled}");
        assert_eq!(cancelled["state"], json!("cancelled"), "cancel before publish: {cancelled}");
        assert!(cancelled["result"].is_null());
        assert!(cancelled["error"].is_null());
        assert!(cancelled["finished_at"].is_u64());
        let _ = release_tx.send(true);
        assert!(!fx.workspace.join("cancel-before").exists(), "cancelled export created dirs");
        assert_eq!(fs::read(manifest_path(&fx.data, &fx.project_id)).unwrap(), manifest_before);
        assert_eq!(tree_digest(&fx.workspace), workspace_before);
        drop(client);
        let _ = handle.await;

        // 2) Cancel after durable publish: job settles completed with real
        // package path/version; never reported cancelled.
        let (entered_tx, _) = tokio::sync::mpsc::unbounded_channel();
        let (published_tx, mut published_rx) = tokio::sync::mpsc::unbounded_channel();
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let server = std::sync::Arc::new(McpServer::with_handler(std::sync::Arc::new(
            PackageGateHandler {
                inner: std::sync::Arc::new(ApplicationHandler::new(fx.data.clone())),
                stage: PackageGateStage::AfterPublish,
                entered: entered_tx,
                published: published_tx,
                release: release_rx,
            },
        )));
        let (mut client, handle) = start_in_process(server).await;
        let relative = "cancel-after/已发布包";
        let (is_error, submitted) = client
            .project_task(
                2,
                &fx.folder,
                "export",
                Some(json!({
                    "format": "package",
                    "version": "v1",
                    "project_id": fx.project_id,
                    "path": relative
                })),
                true,
            )
            .await;
        assert!(!is_error, "job submit failed: {submitted}");
        let job_id = submitted["job_id"].as_str().unwrap().to_string();
        tokio::time::timeout(Duration::from_secs(30), published_rx.recv())
            .await
            .expect("timeout waiting durable publish gate")
            .expect("published message");
        let root = fx.workspace.canonicalize().unwrap().join(relative);
        assert!(root.join(DELIVERY_FCPXML_RELATIVE_PATH).is_file(), "package not published");
        let (is_error, cancelled) = client
            .tool(3, "job_cancel", json!({"job_id": job_id}))
            .await;
        assert!(!is_error, "job_cancel failed: {cancelled}");
        assert_eq!(
            cancelled["state"],
            json!("completed"),
            "published package cancel must not lie: {cancelled}"
        );
        assert_eq!(cancelled["result"]["ok"], json!(true));
        assert_eq!(cancelled["result"]["result"]["format"], json!("package"));
        assert_eq!(cancelled["result"]["result"]["version"]["id"], json!(fx.v1_id));
        assert_eq!(cancelled["result"]["result"]["path"], json!(root));
        assert!(validate_delivery_package_references(&root).portable_after_relocation);
        let _ = release_tx.send(true);
        // Repeated cancel/status stays terminal and does not rewrite finished_at.
        let (is_error, repeated) = client
            .tool(4, "job_cancel", json!({"job_id": job_id}))
            .await;
        assert!(!is_error);
        assert_eq!(repeated["state"], json!("completed"));
        assert_eq!(repeated["finished_at"], cancelled["finished_at"]);
        drop(client);
        let _ = handle.await;
    })
    .await
    .expect("cancel test deadline");
}

#[cfg(unix)]
mod owner_package_route {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    fn wait_until(deadline: Duration, label: &str, mut check: impl FnMut() -> bool) {
        let started = Instant::now();
        loop {
            if check() {
                return;
            }
            if started.elapsed() >= deadline {
                panic!("timed out waiting for {label}");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    struct DesktopService {
        child: Child,
        stdin: Option<ChildStdin>,
        endpoint: PathBuf,
        stderr: Option<thread::JoinHandle<String>>,
    }

    impl DesktopService {
        fn start(data: &Path) -> Self {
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
                .arg("--desktop")
                .env("CUTLINE_DATA", data)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = command.spawn().expect("spawn cutline --desktop");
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
            let line = line_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("service ready line");
            assert!(
                line.trim_end().starts_with("Cutline: http://127.0.0.1:"),
                "unexpected ready line: {line:?}"
            );
            let channel_dir = cutline::session::transport::owner::owner_channel_dir(data)
                .expect("owner channel dir");
            let endpoint = channel_dir.join("cutline.sock");
            wait_until(Duration::from_secs(5), "owner endpoint", || endpoint.exists());
            Self { child, stdin, endpoint, stderr: Some(stderr_thread) }
        }

        fn stop_graceful(mut self) -> String {
            drop(self.stdin.take());
            let started = Instant::now();
            loop {
                match self.child.try_wait().expect("poll service") {
                    Some(_) => break,
                    None if started.elapsed() < Duration::from_secs(20) => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    None => {
                        let _ = self.child.kill();
                        let _ = self.child.wait();
                        panic!("service did not exit gracefully");
                    }
                }
            }
            self.stderr.take().map(|h| h.join().unwrap_or_default()).unwrap_or_default()
        }
    }

    impl Drop for DesktopService {
        fn drop(&mut self) {
            drop(self.stdin.take());
            if matches!(self.child.try_wait(), Ok(None)) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
            if let Some(handle) = self.stderr.take() {
                let _ = handle.join();
            }
        }
    }

    fn raw_send_drop(endpoint: &Path, request: &Value) {
        let mut stream = UnixStream::connect(endpoint).expect("connect raw owner");
        let mut line = serde_json::to_vec(request).expect("serialize raw owner request");
        line.push(b'\n');
        stream.write_all(&line).expect("write raw owner request");
        let _ = stream.flush();
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }

    #[test]
    fn owner_routes_package_export_writes_export_marker_and_resend_reuses_package() {
        let fx = create_small_v1(&[], "owner 成包字幕");
        let service = DesktopService::start(&fx.data);
        let canonical_data = fs::canonicalize(&fx.data).unwrap();
        let data_text = canonical_data.to_str().unwrap().to_string();

        // 1) MCP routed through the real desktop owner process publishes a
        // package and leaves a published export-attempt marker.
        let mut mcp = McpClient::spawn(&fx.data, &[]);
        mcp.initialize();
        let routed = expect_ok(
            mcp.project_task(
                &fx.folder,
                "export",
                Some(json!({
                    "format": "package",
                    "version": "v1",
                    "project_id": fx.project_id,
                    "path": "cutline-exports/owner-routed"
                })),
                false,
            ),
            "owner-routed package export",
        );
        assert_eq!(routed["result"]["published"], json!(true));
        assert_eq!(routed["result"]["version"]["id"], json!(fx.v1_id));
        let routed_root = PathBuf::from(routed["result"]["path"].as_str().unwrap());
        assert!(validate_delivery_package_references(&routed_root).portable_after_relocation);
        let project_dir = fx.data.join("projects").join(&fx.project_id);
        let marker_files: Vec<PathBuf> = fs::read_dir(&project_dir)
            .unwrap()
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().starts_with(".export-attempt-"))
                    .unwrap_or(false)
            })
            .collect();
        assert_eq!(marker_files.len(), 1, "expected one export-attempt marker: {marker_files:?}");
        let marker: Value =
            serde_json::from_slice(&fs::read(&marker_files[0]).unwrap()).unwrap();
        assert_eq!(marker["format"], json!("package"));
        assert_eq!(marker["state"], json!("published"));
        assert_eq!(marker["project_id"], json!(fx.project_id));
        assert_eq!(marker["revision_id"], json!(fx.v1_id));
        assert_eq!(marker["relative_path"], json!("cutline-exports/owner-routed"));
        let manifest_bytes = fs::read(routed_root.join(DELIVERY_MANIFEST_FILENAME)).unwrap();
        assert_eq!(marker["sha256"], json!(sha256_hex(&manifest_bytes)));

        // 2) Raw owner tool.call with explicit operation_id + dropped response:
        // package publishes and marker records published state; a later MCP
        // resend reuses the package without overwriting/new directories.
        let drop_relative = "cutline-exports/owner-drop";
        let drop_call = json!({
            "call": "project_task",
            "folder": fx.folder,
            "job": false,
            "action": {
                "action": "export",
                "format": "package",
                "version": fx.v1_id,
                "project_id": fx.project_id,
                "path": drop_relative,
                "overwrite": false,
                "operation_id": "d02-owner-drop-1"
            }
        });
        raw_send_drop(
            &service.endpoint,
            &json!({
                "id": 1,
                "method": "tool.call",
                "params": {
                    "protocol_version": 1,
                    "data_dir": data_text,
                    "request_id": "d02-raw-drop-transport-id",
                    "call": drop_call
                }
            }),
        );
        let drop_root = fx.workspace.canonicalize().unwrap().join(drop_relative);
        let drop_marker_path = project_dir.join(".export-attempt-d02-owner-drop-1.json");
        wait_until(Duration::from_secs(30), "dropped-response package and published marker", || {
            let marker_ok = fs::read_to_string(&drop_marker_path)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .is_some_and(|value| value["state"] == json!("published"));
            marker_ok && drop_root.join(DELIVERY_FCPXML_RELATIVE_PATH).is_file()
        });
        let drop_marker: Value =
            serde_json::from_slice(&fs::read(&drop_marker_path).unwrap()).unwrap();
        assert_eq!(drop_marker["format"], json!("package"));
        assert_eq!(drop_marker["state"], json!("published"));
        assert_eq!(drop_marker["relative_path"], json!(drop_relative));
        assert!(validate_delivery_package_references(&drop_root).portable_after_relocation);
        let drop_digest = tree_digest(&drop_root);
        let reused = expect_ok(
            mcp.project_task(
                &fx.folder,
                "export",
                Some(json!({
                    "format": "package",
                    "version": "v1",
                    "project_id": fx.project_id,
                    "path": drop_relative
                })),
                false,
            ),
            "resend after lost owner response",
        );
        assert_eq!(reused["result"]["reused_existing"], json!(true));
        assert_eq!(reused["result"]["published"], json!(false));
        assert_eq!(reused["result"]["path"], json!(drop_root));
        assert_eq!(tree_digest(&drop_root), drop_digest);

        let (status, stdout, stderr) = mcp.finish();
        assert!(status.success(), "mcp exit: {stderr}");
        assert!(stderr.is_empty(), "mcp stderr: {stderr}");
        assert!(!stdout.trim().is_empty());
        let service_stderr = service.stop_graceful();
        assert!(!service_stderr.contains("panic"), "service stderr: {service_stderr}");
    }
}
