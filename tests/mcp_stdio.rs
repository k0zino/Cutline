//! T09-B: stdio MCP protocol, shared tool schemas, read-only application reuse,
//! async export jobs, cancellation and Codex plugin scaffolding.
//!
//! Real-binary tests spawn `CARGO_BIN_EXE_cutline mcp serve --data <temp>` and
//! strictly parse every stdout line as JSON-RPC. Cancellation tests use the
//! library API (`McpServer::with_handler`) over an in-process duplex transport
//! with channels so timing is deterministic and no test-only CLI backdoor is
//! exposed to production.

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

use cutline::{
    mcp::{
        DEFAULT_MAX_INPUT_LINE_BYTES, DEFAULT_MAX_JOBS, DEFAULT_MAX_JOB_RESULT_BYTES,
        DEFAULT_MAX_OUTPUT_BYTES, McpServer, ToolCall, ToolError, ToolFuture, ToolHandler,
        TransportConfig,
    },
    project::{
        Asset, Caption, CaptionColor, CaptionPosition, CaptionStyle, Clip, Revision,
    },
    render,
    store::Store,
    time::Rate,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader as AsyncBufReader};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Real process stdio client
// ---------------------------------------------------------------------------

struct Finished {
    status: ExitStatus,
    lines: Vec<String>,
    stderr: String,
}

impl Finished {
    fn assert_clean_ok(&self, expected_lines: usize) {
        assert!(self.status.success(), "server exited with {:?}; stderr={:?}", self.status, self.stderr);
        assert!(self.stderr.is_empty(), "stderr must be quiet by default: {:?}", self.stderr);
        assert_eq!(
            self.lines.len(),
            expected_lines,
            "unexpected stdout line count: {:?}",
            self.lines
        );
        for line in &self.lines {
            let value: Value = serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("stdout line is not JSON ({error}): {line:?}"));
            match &value {
                Value::Object(_) => assert_protocol_response(&value, line),
                Value::Array(items) => {
                    assert!(!items.is_empty(), "empty batch response line: {line:?}");
                    for item in items {
                        assert_protocol_response(item, line);
                    }
                }
                _ => panic!("stdout line is not a JSON-RPC response or batch: {line:?}"),
            }
        }
    }
}

fn assert_protocol_response(value: &Value, line: &str) {
    assert_eq!(value["jsonrpc"], "2.0", "non-protocol stdout line: {line:?}");
    assert!(
        value.get("result").is_some() || value.get("error").is_some(),
        "not a response: {line:?}"
    );
}

struct StdioClient {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    stdout_thread: Option<thread::JoinHandle<Vec<String>>>,
    stderr_thread: Option<thread::JoinHandle<String>>,
}

impl StdioClient {
    fn spawn(mut command: Command) -> Self {
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn cutline mcp serve");
        let stdin = child.stdin.take().expect("child stdin");
        let stdout = child.stdout.take().expect("child stdout");
        let stderr = child.stderr.take().expect("child stderr");
        let (tx, lines) = mpsc::channel();
        let stdout_thread = thread::spawn(move || {
            let mut reader = std::io::BufReader::new(stdout);
            let mut raw_lines = Vec::new();
            let mut buffer = String::new();
            loop {
                buffer.clear();
                match std::io::BufRead::read_line(&mut reader, &mut buffer) {
                    Ok(0) => break,
                    Ok(_) => {
                        let line = buffer.trim_end_matches(['\n', '\r']).to_string();
                        raw_lines.push(line.clone());
                        if tx.send(line).is_err() {
                            // Keep draining until EOF so the child never blocks on stdout.
                        }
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
            child,
            stdin: Some(stdin),
            lines,
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
        }
    }

    fn send_line(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(line.as_bytes()).expect("write stdin line");
        stdin.write_all(b"\n").expect("write newline");
        stdin.flush().expect("flush stdin");
    }

    fn send_value(&mut self, value: &Value) {
        self.send_line(&serde_json::to_string(value).expect("serialize JSON"));
    }

    fn send_raw(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(bytes).expect("write raw stdin");
        stdin.flush().expect("flush stdin");
    }

    fn recv(&self) -> Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(20))
            .unwrap_or_else(|_| panic!("timed out waiting for MCP response; stderr will be checked at finish"));
        serde_json::from_str(&line).unwrap_or_else(|error| panic!("stdout line is not JSON ({error}): {line:?}"))
    }

    fn finish(mut self) -> Finished {
        drop(self.stdin.take());
        let status = self.child.wait().expect("wait for cutline child");
        let lines = self.stdout_thread.take().expect("stdout thread").join().expect("stdout thread join");
        let stderr = self.stderr_thread.take().expect("stderr thread").join().expect("stderr thread join");
        Finished { status, lines, stderr }
    }
}

fn clean_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cutline"));
    for key in [
        "CUTLINE_URL",
        "CUTLINE_INTERNAL_TOKEN",
        "CUTLINE_PROJECT_ID",
        "CUTLINE_DATA",
        "CUTLINE_PORT",
    ] {
        command.env_remove(key);
    }
    command
}

fn spawn_mcp(data_dir: &Path) -> StdioClient {
    let mut command = clean_command();
    command.arg("mcp").arg("serve").arg("--data").arg(data_dir);
    StdioClient::spawn(command)
}

fn request(id: Value, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

fn rpc_call(client: &mut StdioClient, id: Value, method: &str, params: Value) -> Value {
    client.send_value(&request(id.clone(), method, params));
    let response = client.recv();
    assert_eq!(response["jsonrpc"], "2.0", "bad jsonrpc envelope: {response}");
    assert_eq!(response["id"], id, "unexpected response id: {response}");
    assert!(
        response.get("result").is_some() || response.get("error").is_some(),
        "response has neither result nor error: {response}"
    );
    response
}

fn parse_tool_result(response: &Value) -> (bool, Value) {
    let result = &response["result"];
    assert!(result.is_object(), "tools/call result must be an object: {response}");
    let is_error = result["isError"].as_bool().expect("tools/call result.isError bool");
    let content = result["content"].as_array().expect("tools/call result.content array");
    assert!(!content.is_empty(), "tools/call result.content must not be empty");
    for block in content {
        assert_eq!(block["type"], "text", "only text blocks are expected: {block}");
    }
    let text = content[0]["text"].as_str().expect("text block string");
    let payload: Value = serde_json::from_str(text)
        .unwrap_or_else(|error| panic!("tool text block is not JSON ({error}): {text:?}"));
    (is_error, payload)
}

fn tool_call(client: &mut StdioClient, id: Value, name: &str, arguments: Value) -> (bool, Value) {
    let response = rpc_call(client, id, "tools/call", json!({"name": name, "arguments": arguments}));
    assert!(response.get("error").is_none(), "expected tool result, got JSON-RPC error: {response}");
    parse_tool_result(&response)
}

fn assert_rpc_error(response: &Value, expected_code: i64, expected_id: &Value) {
    assert_eq!(response["id"], *expected_id, "unexpected error id: {response}");
    let error = response.get("error").unwrap_or_else(|| panic!("expected JSON-RPC error: {response}"));
    assert_eq!(error["code"], expected_code, "unexpected error code: {response}");
    assert!(error["message"].as_str().is_some_and(|text| !text.is_empty()), "empty error message: {response}");
}

fn manifest_path(data: &Path, id: Uuid) -> PathBuf {
    data.join("projects").join(id.to_string()).join("project.json")
}

fn manifest_bytes(data: &Path, id: Uuid) -> Vec<u8> {
    fs::read(manifest_path(data, id)).expect("read project.json")
}

fn project_dir_count(data: &Path) -> usize {
    let Ok(entries) = fs::read_dir(data.join("projects")) else {
        return 0;
    };
    entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .count()
}

fn revision_dir_entries(data: &Path, id: Uuid) -> Vec<String> {
    let Ok(entries) = fs::read_dir(data.join("projects").join(id.to_string()).join("revisions")) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect()
}

// ---------------------------------------------------------------------------
// Seeded project with two revisions and captions
// ---------------------------------------------------------------------------

struct SeededProject {
    project_id: Uuid,
    v1_id: Uuid,
    v2_id: Uuid,
    expected_srt_v1: String,
    expected_srt_v2: String,
    expected_fcpxml_v1: String,
    expected_fcpxml_v2: String,
}

fn clip(asset_id: Uuid, out_frame: i64) -> Clip {
    Clip {
        id: Uuid::new_v4(),
        asset_id,
        in_frame: 0,
        out_frame,
        start_frame: 0,
        scale: 1.0,
        focus_x: 50,
        focus_y: 50,
        speed: 1.0,
        gain_db: 0.0,
        transition_in: None,
    }
}

fn caption(start_frame: i64, end_frame: i64, text: &str) -> Caption {
    Caption {
        transcript_asset: None,
        id: Uuid::new_v4(),
        start_frame,
        end_frame,
        text: text.to_string(),
        style: CaptionStyle::Subtitle,
        position: CaptionPosition::Bottom,
        color: CaptionColor::White,
        size: 100,
        highlight: None,
    }
}

async fn seed_two_revisions(data: &Path, workspace_dir: &Path) -> SeededProject {
    let canonical = workspace_dir.canonicalize().expect("canonical workspace");
    let store = Store::open(data).expect("seed Store::open");
    let created = store.create("seeded".into()).await.expect("seed create");
    let project_id = created.id;
    let workspace = store.get(project_id).await.expect("seed workspace");
    let asset_id = Uuid::new_v4();
    let asset = Asset {
        id: asset_id,
        name: "sample.mp4".into(),
        extension: "mp4".into(),
        width: 1920,
        height: 1080,
        frames: 100,
        has_audio: true,
        cuts: vec![],
        samples: vec![],
        external_path: None,
        workspace_rel: None,
    };
    let v1_id = Uuid::new_v4();
    let v2_id = Uuid::new_v4();
    let rate = Rate { num: 25, den: 1 };
    let v1 = Revision {
        id: v1_id,
        number: 1,
        parent: None,
        actor: "test".into(),
        turn_id: Uuid::new_v4(),
        clips: vec![clip(asset_id, 50)],
        rate,
        width: 1920,
        height: 1080,
        frames: 50,
        focus_frame: 0,
        mix: Default::default(),
        overlays: vec![],
        captions: vec![caption(0, 25, "第一版字幕")],
    };
    let v2 = Revision {
        id: v2_id,
        number: 2,
        parent: Some(v1_id),
        actor: "test".into(),
        turn_id: Uuid::new_v4(),
        clips: vec![clip(asset_id, 25)],
        rate,
        width: 1920,
        height: 1080,
        frames: 25,
        focus_frame: 0,
        mix: Default::default(),
        overlays: vec![],
        captions: vec![caption(0, 25, "第二版字幕")],
    };
    workspace
        .update(move |project| {
            project.name = "seed-project".into();
            project.workspace_dir = Some(canonical);
            project.rate = Some(rate);
            project.assets.push(asset);
            project.revisions.push(v1);
            project.revisions.push(v2);
            project.current = Some(v2_id);
            Ok(())
        })
        .await
        .expect("seed project state");
    let snapshot = workspace.snapshot().await;
    let rev1 = snapshot.revision(v1_id).expect("v1");
    let rev2 = snapshot.revision(v2_id).expect("v2");
    let expected_srt_v1 = render::export_srt(rev1);
    let expected_srt_v2 = render::export_srt(rev2);
    let expected_fcpxml_v1 = render::export_fcpxml(&workspace, &snapshot, rev1);
    let expected_fcpxml_v2 = render::export_fcpxml(&workspace, &snapshot, rev2);
    drop(workspace);
    drop(store);
    SeededProject {
        project_id,
        v1_id,
        v2_id,
        expected_srt_v1,
        expected_srt_v2,
        expected_fcpxml_v1,
        expected_fcpxml_v2,
    }
}

// ---------------------------------------------------------------------------
// Test 1: initialize negotiation, notification silence, ping, EOF
// ---------------------------------------------------------------------------

#[tokio::test]
async fn initialize_negotiates_versions_ping_and_ignores_notifications() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data = temp.path().join("data");
    let mut client = spawn_mcp(&data);

    let response = rpc_call(
        &mut client,
        json!(1),
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "stdio-test", "version": "0.1"}
        }),
    );
    let result = &response["result"];
    assert_eq!(result["protocolVersion"], "2025-06-18");
    assert!(result["capabilities"]["tools"].is_object());
    assert_eq!(result["serverInfo"]["name"], "cutline");
    assert_eq!(result["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
    assert!(result["instructions"].as_str().is_some_and(|text| text.contains("export_timeline")));

    for (id, version) in [(json!("v-2025-03"), "2025-03-26"), (json!(2), "2024-11-05")] {
        let response = rpc_call(
            &mut client,
            id,
            "initialize",
            json!({"protocolVersion": version, "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}),
        );
        assert_eq!(response["result"]["protocolVersion"], version);
    }
    let unknown = rpc_call(
        &mut client,
        json!(3),
        "initialize",
        json!({"protocolVersion": "1999-01-01", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}),
    );
    assert_eq!(unknown["result"]["protocolVersion"], "2025-06-18");

    // notifications/initialized and an unknown notification produce no response.
    client.send_value(&notification("notifications/initialized", json!({})));
    client.send_value(&notification("notifications/progress", json!({"progressToken": "p", "progress": 1})));
    client.send_value(&notification("unknown/notification", json!({})));
    let ping = rpc_call(&mut client, json!(4), "ping", json!({}));
    assert_eq!(ping["result"], json!({}));

    let string_id = rpc_call(&mut client, json!("abc"), "ping", Value::Null);
    assert_eq!(string_id["result"], json!({}));
    let null_params = rpc_call(&mut client, json!(5), "ping", Value::Null);
    assert_eq!(null_params["result"], json!({}));

    let finished = client.finish();
    finished.assert_clean_ok(7);
    assert!(!data.exists(), "protocol-only calls must not create the data directory");
}

// ---------------------------------------------------------------------------
// Test 2: tools/list schema + JSON-RPC error codes + malformed lines
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tools_list_schemas_and_protocol_errors_are_strict() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data = temp.path().join("data");
    let mut client = spawn_mcp(&data);

    let list_response = rpc_call(&mut client, json!(1), "tools/list", json!({}));
    let tools = list_response["result"]["tools"].as_array().expect("tools array");
    let names: Vec<&str> = tools.iter().map(|tool| tool["name"].as_str().expect("name")).collect();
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
    let by_name: HashMap<&str, &Value> = tools
        .iter()
        .map(|tool| (tool["name"].as_str().unwrap(), tool))
        .collect();
    for tool in tools {
        assert!(tool["description"].as_str().is_some_and(|text| !text.is_empty()));
        let schema = &tool["inputSchema"];
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        assert!(schema["required"].is_array());
        assert!(schema["properties"].is_object());
    }
    assert_eq!(by_name["project_open"]["inputSchema"]["required"], json!(["folder"]));
    assert_eq!(by_name["project_locate"]["inputSchema"]["required"], json!(["folder"]));
    let inspect_schema = &by_name["inspect_project"]["inputSchema"];
    assert_eq!(inspect_schema["required"], json!(["folder"]));
    assert_eq!(inspect_schema["properties"]["compact"]["type"], "boolean");
    assert_eq!(inspect_schema["properties"]["detail"]["enum"], json!(["json"]));
    assert_eq!(inspect_schema["properties"]["project_id"]["format"], "uuid");
    assert!(inspect_schema["properties"].get("data_dir").is_none());
    let export_schema = &by_name["export_timeline"]["inputSchema"];
    assert_eq!(export_schema["required"], json!(["folder", "format"]));
    assert_eq!(export_schema["properties"]["format"]["enum"], json!(["fcpxml", "srt"]));
    assert_eq!(export_schema["properties"]["job"]["type"], "boolean");
    assert!(export_schema["properties"].get("data_dir").is_none());
    let task_schema = &by_name["project_task"]["inputSchema"];
    assert_eq!(task_schema["required"], json!(["folder", "action"]));
    assert!(task_schema["properties"]["action"]["enum"].as_array().unwrap().contains(&json!("apply_edit")));
    assert!(task_schema["properties"]["action"]["enum"].as_array().unwrap().contains(&json!("export")));
    assert_eq!(task_schema["properties"]["job"]["type"], "boolean");
    assert!(task_schema["properties"].get("data_dir").is_none());
    for tool_name in ["job_status", "job_cancel"] {
        let schema = &by_name[tool_name]["inputSchema"];
        assert_eq!(schema["required"], json!(["job_id"]));
        assert_eq!(schema["properties"]["job_id"]["format"], "uuid");
    }

    // Schema constraints match Rust validation: every tool rejects missing required fields.
    for (index, name) in names.iter().enumerate() {
        let response = rpc_call(
            &mut client,
            json!(100 + index),
            "tools/call",
            json!({"name": name, "arguments": {}}),
        );
        assert_rpc_error(&response, -32602, &json!(100 + index));
    }

    let cases: Vec<(&str, Value)> = vec![
        ("project_open", json!({"folder": "/tmp/x", "data_dir": "/tmp/other"})),
        ("project_open", json!({"folder": 7})),
        ("project_open", json!({"folder": ""})),
        ("project_locate", json!({"folder": ""})),
        ("inspect_project", json!({"folder": "/tmp/x", "detail": "text"})),
        ("inspect_project", json!({"folder": "/tmp/x", "compact": "yes"})),
        ("inspect_project", json!({"folder": "/tmp/x", "project_id": "not-a-uuid"})),
        ("export_timeline", json!({"folder": "/tmp/x", "format": "mp4"})),
        ("export_timeline", json!({"folder": "/tmp/x", "format": "srt", "job": "true"})),
        ("export_timeline", json!({"folder": "/tmp/x", "format": "srt", "project_id": "not-a-uuid"})),
        ("export_timeline", json!({"folder": "/tmp/x", "format": "srt", "version": ""})),
        ("project_task", json!({"folder": "/tmp/x", "action": "shell", "input": {"command": "id"}})),
        ("project_task", json!({"folder": "/tmp/x", "action": "import", "input": {"kind": "video", "path": "a.mp4", "command": "id"}})),
        ("project_task", json!({"folder": "/tmp/x", "action": "open", "input": {"command": "id"}})),
        ("project_task", json!({"folder": "/tmp/x", "action": "open", "job": true})),
        ("project_task", json!({"folder": "/tmp/x", "action": "export", "input": {"format": "exe"}})),
        ("project_task", json!({"folder": "/tmp/x", "action": "apply_edit", "input": {"shell": "id"}})),
        ("project_task", json!({"folder": "/tmp/x", "action": "view_frames", "input": {"frames": []}})),
        ("job_status", json!({"job_id": "not-a-uuid"})),
        ("job_cancel", json!({"job_id": "not-a-uuid"})),
    ];
    for (index, (name, arguments)) in cases.iter().enumerate() {
        let id = json!(200 + index);
        let response = rpc_call(
            &mut client,
            id.clone(),
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        );
        assert_rpc_error(&response, -32602, &id);
    }

    // Unknown tool and malformed tools/call params.
    let unknown_tool = rpc_call(
        &mut client,
        json!(301),
        "tools/call",
        json!({"name": "apply_edit", "arguments": {}}),
    );
    assert_rpc_error(&unknown_tool, -32602, &json!(301));
    let missing_name = rpc_call(&mut client, json!(302), "tools/call", json!({"arguments": {}}));
    assert_rpc_error(&missing_name, -32602, &json!(302));
    let non_object_arguments = rpc_call(
        &mut client,
        json!(303),
        "tools/call",
        json!({"name": "project_open", "arguments": []}),
    );
    assert_rpc_error(&non_object_arguments, -32602, &json!(303));
    let array_params = rpc_call(&mut client, json!(304), "tools/call", json!([1, 2]));
    assert_rpc_error(&array_params, -32602, &json!(304));

    // Business error: unknown job is a tool isError result, not an RPC error.
    let unknown_job_id = Uuid::new_v4().to_string();
    let (is_error, payload) = tool_call(
        &mut client,
        json!(305),
        "job_status",
        json!({"job_id": unknown_job_id}),
    );
    assert!(is_error);
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["error"]["code"], "job_not_found");
    assert!(payload["error"]["message"].as_str().is_some_and(|text| !text.is_empty()));

    // Unknown methods and invalid requests.
    let unknown_method = rpc_call(&mut client, json!(401), "bogus/method", json!({}));
    assert_rpc_error(&unknown_method, -32601, &json!(401));
    let invalid_json = {
        client.send_raw(b"{not valid json\n");
        client.recv()
    };
    assert_rpc_error(&invalid_json, -32700, &Value::Null);
    let invalid_utf8 = {
        client.send_raw(b"\xff\xfe\n");
        client.recv()
    };
    assert_rpc_error(&invalid_utf8, -32700, &Value::Null);
    let array_message = {
        client.send_raw(b"[]\n");
        client.recv()
    };
    assert_rpc_error(&array_message, -32600, &Value::Null);
    // A malformed object without id is notification-like and must produce no response.
    client.send_line("{}");
    for (id, raw) in [
        (json!(402), r#"{"jsonrpc":"1.0","id":402,"method":"ping"}"#),
        (json!(403), r#"{"jsonrpc":"2.0","id":403}"#),
        (json!(404), r#"{"jsonrpc":"2.0","id":404,"method":7}"#),
        (Value::Null, r#"{"jsonrpc":"2.0","id":true,"method":"ping"}"#),
    ] {
        client.send_line(raw);
        let response = client.recv();
        assert_rpc_error(&response, -32600, &id);
    }

    // Server still works after malformed input; ping response also proves no
    // hidden response was emitted for the id-less `{}` line above.
    let ping = rpc_call(&mut client, json!(500), "ping", json!({}));
    assert_eq!(ping["result"], json!({}));

    let finished = client.finish();
    // 1 list + 7 missing-required + 20 bad args + 4 malformed tools/call + 1 job_status
    // + 1 unknown method + 2 parse errors + 1 array + 4 invalid requests + 1 ping = 42
    finished.assert_clean_ok(42);
    assert!(!data.exists(), "invalid protocol/tool calls must not create the data directory");
}

// ---------------------------------------------------------------------------
// Test 3: project_open / project_locate / inspect_project + authorization
// ---------------------------------------------------------------------------

#[tokio::test]
async fn project_open_locate_inspect_authorization_and_no_forged_session_dependency() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("ws");
    fs::create_dir_all(&workspace).expect("workspace dir");
    fs::write(workspace.join("notes.md"), "# 提纲\n").expect("write workspace doc");
    let canonical_workspace = workspace.canonicalize().expect("canonical ws");
    let data = temp.path().join("data");
    let decoy_data = temp.path().join("decoy-data");
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
    let forged_url = format!("http://{}", listener.local_addr().expect("listener addr"));
    let forged_project = Uuid::new_v4().to_string();

    let mut command = clean_command();
    command.arg("mcp").arg("serve").arg("--data").arg(&data);
    command
        .env("CUTLINE_URL", &forged_url)
        .env("CUTLINE_INTERNAL_TOKEN", "forged-internal-token")
        .env("CUTLINE_PROJECT_ID", &forged_project)
        .env("CUTLINE_DATA", &decoy_data);
    let mut client = StdioClient::spawn(command);
    let folder = workspace.to_str().expect("utf8 workspace").to_string();

    // Read-only operations before open must not create the data directory.
    for (index, (name, args)) in [
        (
            "project_locate",
            json!({"folder": folder}),
        ),
        (
            "inspect_project",
            json!({"folder": folder}),
        ),
        (
            "export_timeline",
            json!({"folder": folder, "format": "srt"}),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let (is_error, payload) = tool_call(&mut client, json!(10 + index), name, args);
        assert!(is_error, "{name} should be a tool error before open");
        assert_eq!(payload["ok"], false);
        assert_eq!(payload["error"]["code"], "project_not_found");
        assert!(!data.exists(), "{name} must not create data dir");
    }

    // Unauthorized folders: data dir, missing path, regular file, data subdir.
    let file = temp.path().join("not-a-dir.txt");
    fs::write(&file, "x").expect("write file");
    for (index, bad) in [
        data.to_str().unwrap().to_string(),
        temp.path().join("missing-dir").to_str().unwrap().to_string(),
        file.to_str().unwrap().to_string(),
    ]
    .into_iter()
    .enumerate()
    {
        let (is_error, payload) = tool_call(
            &mut client,
            json!(20 + index),
            "project_open",
            json!({"folder": bad}),
        );
        assert!(is_error);
        assert_eq!(payload["error"]["code"], "unauthorized_directory");
    }
    assert!(!data.exists(), "unauthorized calls must not create the data directory");

    // First open creates an empty bound project and indexes workspace docs only.
    let (is_error, opened) = tool_call(
        &mut client,
        json!(30),
        "project_open",
        json!({"folder": folder}),
    );
    assert!(!is_error);
    assert_eq!(opened["ok"], true);
    assert_eq!(opened["command"], "project.open");
    assert_eq!(opened["data_dir"], json!(data.canonicalize().expect("canon data")));
    let project = &opened["project"];
    assert_eq!(project["name"], "ws");
    assert_eq!(project["workspace_dir"], json!(canonical_workspace));
    assert_eq!(project["created"], true);
    assert_eq!(project["version_count"], 0);
    assert_eq!(project["current_revision"], Value::Null);
    let project_id = Uuid::parse_str(project["id"].as_str().expect("id")).expect("project uuid");
    assert_eq!(project_dir_count(&data), 1);
    assert_eq!(revision_dir_entries(&data, project_id), Vec::<String>::new());
    let bytes_before = manifest_bytes(&data, project_id);

    // Re-open reuses binding; manifest bytes stay unchanged.
    let (_, reopened) = tool_call(
        &mut client,
        json!(31),
        "project_open",
        json!({"folder": folder}),
    );
    assert_eq!(reopened["project"]["id"], json!(project_id));
    assert_eq!(reopened["project"]["created"], false);
    assert_eq!(reopened["project"]["version_count"], 0);
    assert_eq!(manifest_bytes(&data, project_id), bytes_before);
    assert_eq!(project_dir_count(&data), 1);

    let (_, located) = tool_call(
        &mut client,
        json!(32),
        "project_locate",
        json!({"folder": folder}),
    );
    assert_eq!(located["ok"], true);
    assert_eq!(located["command"], "project.locate");
    assert_eq!(located["project"]["id"], json!(project_id));
    assert_eq!(located["project"]["workspace_dir"], json!(canonical_workspace));
    assert!(located["project"].get("created").is_none());
    assert_eq!(manifest_bytes(&data, project_id), bytes_before);

    // Default inspect returns the same project_view JSON as CLI/application.
    let (is_error, inspected) = tool_call(
        &mut client,
        json!(33),
        "inspect_project",
        json!({"folder": folder}),
    );
    assert!(!is_error);
    assert_eq!(inspected["ok"], true);
    assert_eq!(inspected["command"], "inspect");
    assert_eq!(inspected["project"]["id"], json!(project_id));
    assert_eq!(inspected["summary"], "0 个素材 · 0 个片段");
    assert_eq!(inspected["content"]["workspace_files"], json!(["notes.md"]));
    assert_eq!(inspected["content"]["assets"], json!([]));
    assert_eq!(inspected["content"]["current_revision"], Value::Null);
    assert_eq!(inspected["content"]["project_name"], "ws");
    assert_eq!(inspected["content"]["user_workspace_dir"], json!(canonical_workspace));
    assert!(!inspected.to_string().contains("session_token"));
    assert_eq!(manifest_bytes(&data, project_id), bytes_before);

    let (_, compact) = tool_call(
        &mut client,
        json!(34),
        "inspect_project",
        json!({"folder": folder, "compact": true}),
    );
    let compact_text = compact["content"].as_str().expect("compact content string");
    assert!(compact_text.contains("Assets: (none)"));
    assert!(compact_text.contains("Timeline: empty (expected_revision: null)"));
    assert!(compact_text.contains("Workspace docs: notes.md"));
    assert_eq!(manifest_bytes(&data, project_id), bytes_before);

    // detail=json forces JSON even with compact=true.
    let (_, forced_json) = tool_call(
        &mut client,
        json!(35),
        "inspect_project",
        json!({"folder": folder, "compact": true, "detail": "json"}),
    );
    assert_eq!(forced_json["content"], inspected["content"]);

    // project_id matching succeeds; mismatch is structured and does not leak ids.
    let (_, matched) = tool_call(
        &mut client,
        json!(36),
        "inspect_project",
        json!({"folder": folder, "project_id": project_id.to_string()}),
    );
    assert_eq!(matched["project"]["id"], json!(project_id));
    let other_id = Uuid::new_v4();
    let (is_error, mismatch) = tool_call(
        &mut client,
        json!(37),
        "inspect_project",
        json!({"folder": folder, "project_id": other_id.to_string()}),
    );
    assert!(is_error);
    assert_eq!(mismatch["ok"], false);
    assert_eq!(mismatch["error"]["code"], "project_mismatch");
    let message = mismatch["error"]["message"].as_str().expect("message");
    assert!(!message.contains(&project_id.to_string()));
    assert!(!message.contains(&other_id.to_string()));

    // Data directory descendants are unauthorized even after it exists.
    let data_sub = data.join("sub");
    fs::create_dir_all(&data_sub).expect("data subdir");
    for (index, bad) in [
        data.to_str().unwrap().to_string(),
        data_sub.to_str().unwrap().to_string(),
    ]
    .into_iter()
    .enumerate()
    {
        let (is_error, payload) = tool_call(
            &mut client,
            json!(40 + index),
            "project_open",
            json!({"folder": bad}),
        );
        assert!(is_error);
        assert_eq!(payload["error"]["code"], "unauthorized_directory");
    }
    assert_eq!(project_dir_count(&data), 1);
    assert_eq!(manifest_bytes(&data, project_id), bytes_before);

    // Corrupt sibling projects must not leak warnings into stdout/stderr.
    let corrupt_dir = data.join("projects").join(Uuid::new_v4().to_string());
    fs::create_dir_all(&corrupt_dir).expect("corrupt sibling dir");
    fs::write(corrupt_dir.join("project.json"), b"{not valid json").expect("write corrupt sibling");
    let (_, located_with_corrupt) = tool_call(
        &mut client,
        json!(42),
        "project_locate",
        json!({"folder": folder}),
    );
    assert_eq!(located_with_corrupt["project"]["id"], json!(project_id));
    assert_eq!(manifest_bytes(&data, project_id), bytes_before);
    assert_eq!(project_dir_count(&data), 2);

    listener.set_nonblocking(true).expect("nonblocking listener");
    match listener.accept() {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        Ok((_stream, addr)) => panic!("MCP tool calls must not open HTTP connections, got {addr}"),
        Err(error) => panic!("unexpected accept error: {error}"),
    }
    assert!(!decoy_data.exists(), "CUTLINE_DATA decoy must be ignored when --data is set");

    let finished = client.finish();
    // 3 project_not_found + 3 unauthorized + open + reopen + locate + inspect
    // + compact + forced_json + matched + mismatch + 2 unauthorized + locate = 17
    finished.assert_clean_ok(17);
}

// ---------------------------------------------------------------------------
// Test 4: seeded project inspect + read-only SRT/FCPXML exports
// ---------------------------------------------------------------------------

#[tokio::test]
async fn seeded_project_inspect_and_readonly_exports_cover_versions_and_errors() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("ws");
    fs::create_dir_all(&workspace).expect("workspace dir");
    let data = temp.path().join("data");
    let seeded = seed_two_revisions(&data, &workspace).await;
    let folder = workspace.to_str().expect("utf8 workspace").to_string();
    let bytes_before = manifest_bytes(&data, seeded.project_id);
    let mut client = spawn_mcp(&data);

    let (_, located) = tool_call(
        &mut client,
        json!(1),
        "project_locate",
        json!({"folder": folder}),
    );
    assert_eq!(located["project"]["id"], json!(seeded.project_id));
    assert_eq!(located["project"]["version_count"], 2);
    assert_eq!(
        located["project"]["current_revision"],
        json!({"id": seeded.v2_id, "number": 2})
    );

    let (is_error, inspected) = tool_call(
        &mut client,
        json!(2),
        "inspect_project",
        json!({"folder": folder}),
    );
    assert!(!is_error);
    assert_eq!(inspected["summary"], "1 个素材 · 1 个片段");
    assert_eq!(inspected["project"]["version_count"], 2);
    assert_eq!(inspected["content"]["current_revision"]["id"], json!(seeded.v2_id));
    assert_eq!(inspected["content"]["current_revision"]["number"], 2);
    assert_eq!(inspected["content"]["assets"][0]["alias"], "a1");
    assert_eq!(inspected["content"]["frame_rate"], json!({"num": 25, "den": 1}));
    assert!(!inspected.to_string().contains("session_token"));

    let (_, compact) = tool_call(
        &mut client,
        json!(3),
        "inspect_project",
        json!({"folder": folder, "compact": true}),
    );
    let compact_text = compact["content"].as_str().expect("compact string");
    assert!(compact_text.contains("Current Timeline: v2"));
    assert!(compact_text.contains("第二版字幕"));
    assert!(!compact_text.contains("session_token"));

    // SRT current/v1/uuid.
    let (is_error, srt_current) = tool_call(
        &mut client,
        json!(4),
        "export_timeline",
        json!({"folder": folder, "format": "srt"}),
    );
    assert!(!is_error);
    assert_eq!(srt_current["ok"], true);
    assert_eq!(srt_current["command"], "export.timeline");
    assert_eq!(srt_current["project"]["id"], json!(seeded.project_id));
    assert_eq!(srt_current["format"], "srt");
    assert_eq!(srt_current["version"], json!({"id": seeded.v2_id, "number": 2}));
    assert_eq!(srt_current["content"], seeded.expected_srt_v2);
    assert!(srt_current["content"].as_str().unwrap().contains("第二版字幕"));
    assert!(srt_current["note"].as_str().unwrap().contains("未写入磁盘"));

    let (_, srt_v1) = tool_call(
        &mut client,
        json!(5),
        "export_timeline",
        json!({"folder": folder, "format": "srt", "version": "v1"}),
    );
    assert_eq!(srt_v1["version"], json!({"id": seeded.v1_id, "number": 1}));
    assert_eq!(srt_v1["content"], seeded.expected_srt_v1);
    assert!(srt_v1["content"].as_str().unwrap().contains("第一版字幕"));

    let (_, srt_v1_uuid) = tool_call(
        &mut client,
        json!(6),
        "export_timeline",
        json!({"folder": folder, "format": "srt", "version": seeded.v1_id.to_string()}),
    );
    assert_eq!(srt_v1_uuid["version"]["id"], json!(seeded.v1_id));
    assert_eq!(srt_v1_uuid["content"], seeded.expected_srt_v1);

    // FCPXML v1/current + explicit matching project_id.
    let (_, fcpxml_v1) = tool_call(
        &mut client,
        json!(7),
        "export_timeline",
        json!({
            "folder": folder,
            "format": "fcpxml",
            "version": "v1",
            "project_id": seeded.project_id.to_string()
        }),
    );
    assert_eq!(fcpxml_v1["format"], "fcpxml");
    assert_eq!(fcpxml_v1["version"], json!({"id": seeded.v1_id, "number": 1}));
    assert_eq!(fcpxml_v1["content"], seeded.expected_fcpxml_v1);
    let xml_v1 = fcpxml_v1["content"].as_str().expect("fcpxml text");
    assert!(xml_v1.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
    assert!(xml_v1.contains("<fcpxml version=\"1.10\">"));
    assert!(xml_v1.contains("第一版字幕"));
    let note = fcpxml_v1["note"].as_str().expect("fcpxml note");
    assert!(note.contains("Final Cut Pro"));
    assert!(note.contains("未") && note.contains("导入"));

    let (_, fcpxml_current) = tool_call(
        &mut client,
        json!(8),
        "export_timeline",
        json!({"folder": folder, "format": "fcpxml", "version": "current"}),
    );
    assert_eq!(fcpxml_current["version"], json!({"id": seeded.v2_id, "number": 2}));
    assert_eq!(fcpxml_current["content"], seeded.expected_fcpxml_v2);
    assert!(fcpxml_current["content"].as_str().unwrap().contains("第二版字幕"));

    // Mismatched project_id, unknown versions, unbound folder.
    let other_id = Uuid::new_v4();
    let (is_error, mismatch) = tool_call(
        &mut client,
        json!(9),
        "export_timeline",
        json!({
            "folder": folder,
            "format": "srt",
            "version": "v1",
            "project_id": other_id.to_string()
        }),
    );
    assert!(is_error);
    assert_eq!(mismatch["error"]["code"], "project_mismatch");
    assert!(!mismatch.to_string().contains(&seeded.project_id.to_string()));
    assert!(!mismatch.to_string().contains(&other_id.to_string()));

    for (index, version) in ["v99", &Uuid::new_v4().to_string()].into_iter().enumerate() {
        let (is_error, payload) = tool_call(
            &mut client,
            json!(10 + index),
            "export_timeline",
            json!({"folder": folder, "format": "srt", "version": version}),
        );
        assert!(is_error);
        assert_eq!(payload["error"]["code"], "revision_not_found");
    }
    let unbound = temp.path().join("unbound-ws");
    fs::create_dir_all(&unbound).expect("unbound ws");
    let (is_error, unbound_error) = tool_call(
        &mut client,
        json!(12),
        "export_timeline",
        json!({"folder": unbound.to_str().unwrap(), "format": "srt"}),
    );
    assert!(is_error);
    assert_eq!(unbound_error["error"]["code"], "project_not_found");

    // No manifest changes, no revisions created, no files written by export.
    assert_eq!(manifest_bytes(&data, seeded.project_id), bytes_before);
    assert_eq!(revision_dir_entries(&data, seeded.project_id), Vec::<String>::new());
    assert_eq!(project_dir_count(&data), 1);

    let finished = client.finish();
    // locate + inspect + compact + srt current/v1/uuid + fcpxml v1/current
    // + mismatch + 2 revision errors + unbound = 12
    finished.assert_clean_ok(12);
}

// ---------------------------------------------------------------------------
// Test 5: async export jobs (real binary) + session isolation
// ---------------------------------------------------------------------------

async fn poll_job_until_terminal(
    client: &mut StdioClient,
    next_id: &mut u64,
    job_id: &str,
) -> Value {
    for _ in 0..200 {
        let id = json!(*next_id);
        *next_id += 1;
        let (is_error, payload) = tool_call(client, id, "job_status", json!({"job_id": job_id}));
        assert!(!is_error, "job_status failed: {payload}");
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["command"], "job.status");
        assert_eq!(payload["job_id"], job_id);
        let state = payload["state"].as_str().expect("state string");
        if matches!(state, "completed" | "failed" | "cancelled") {
            return payload;
        }
        assert!(matches!(state, "queued" | "running"), "unexpected state: {payload}");
        assert!(payload["finished_at"].is_null());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("job {job_id} did not reach a terminal state");
}

async fn submit_export_job(
    client: &mut StdioClient,
    id: Value,
    arguments: Value,
) -> (Uuid, Value) {
    let (is_error, payload) = tool_call(client, id, "export_timeline", arguments);
    assert!(!is_error, "job submission failed: {payload}");
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["command"], "export.timeline");
    assert_eq!(payload["tool"], "export_timeline");
    let job_id = Uuid::parse_str(payload["job_id"].as_str().expect("job_id")).expect("job uuid");
    let state = payload["state"].as_str().expect("state");
    assert!(
        matches!(state, "queued" | "running" | "completed" | "failed" | "cancelled"),
        "unexpected initial job state: {payload}"
    );
    assert!(payload["created_at"].is_u64());
    assert!(payload["error"].is_null() || payload["error"].is_object());
    (job_id, payload)
}

#[tokio::test]
async fn async_export_jobs_are_queryable_completed_idempotent_and_session_isolated() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("ws");
    fs::create_dir_all(&workspace).expect("workspace dir");
    let data = temp.path().join("data");
    let seeded = seed_two_revisions(&data, &workspace).await;
    let folder = workspace.to_str().expect("utf8 workspace").to_string();
    let bytes_before = manifest_bytes(&data, seeded.project_id);
    let mut client = spawn_mcp(&data);
    let mut next_id = 1u64;

    let (job_id, initial) = submit_export_job(
        &mut client,
        json!(next_id),
        json!({"folder": folder, "format": "srt", "version": "current", "job": true}),
    )
    .await;
    next_id += 1;
    assert_eq!(initial["job_id"], json!(job_id.to_string()));

    let completed = poll_job_until_terminal(&mut client, &mut next_id, &job_id.to_string()).await;
    assert_eq!(completed["state"], "completed");
    assert_eq!(completed["tool"], "export_timeline");
    assert!(completed["created_at"].is_u64());
    assert!(completed["started_at"].is_u64());
    assert!(completed["finished_at"].is_u64());
    assert!(completed["error"].is_null());
    assert_eq!(completed["result"]["ok"], true);
    assert_eq!(completed["result"]["format"], "srt");
    assert_eq!(
        completed["result"]["version"],
        json!({"id": seeded.v2_id, "number": 2})
    );
    assert_eq!(completed["result"]["content"], seeded.expected_srt_v2);
    let finished_at = completed["finished_at"].clone();

    // Cancelling a completed job is idempotent and preserves result/timestamps.
    let (is_error, cancel_completed) = tool_call(
        &mut client,
        json!(next_id),
        "job_cancel",
        json!({"job_id": job_id.to_string()}),
    );
    next_id += 1;
    assert!(!is_error);
    assert_eq!(cancel_completed["ok"], true);
    assert_eq!(cancel_completed["command"], "job.cancel");
    assert_eq!(cancel_completed["state"], "completed");
    assert_eq!(cancel_completed["finished_at"], finished_at);
    assert_eq!(cancel_completed["result"]["content"], seeded.expected_srt_v2);

    let (_, repeat_cancel) = tool_call(
        &mut client,
        json!(next_id),
        "job_cancel",
        json!({"job_id": job_id.to_string()}),
    );
    next_id += 1;
    assert_eq!(repeat_cancel["state"], "completed");
    assert_eq!(repeat_cancel["finished_at"], finished_at);
    assert_eq!(repeat_cancel["result"]["content"], seeded.expected_srt_v2);

    // A failing export job keeps its structured error.
    let (failed_job_id, _) = submit_export_job(
        &mut client,
        json!(next_id),
        json!({"folder": folder, "format": "srt", "version": "v99", "job": true}),
    )
    .await;
    next_id += 1;
    let failed = poll_job_until_terminal(&mut client, &mut next_id, &failed_job_id.to_string()).await;
    assert_eq!(failed["state"], "failed");
    assert!(failed["result"].is_null());
    assert!(failed["started_at"].is_u64());
    assert!(failed["finished_at"].is_u64());
    assert_eq!(failed["error"]["code"], "revision_not_found");
    assert!(failed["error"]["message"].as_str().is_some_and(|text| !text.is_empty()));
    let failed_finished_at = failed["finished_at"].clone();
    let (_, cancel_failed) = tool_call(
        &mut client,
        json!(next_id),
        "job_cancel",
        json!({"job_id": failed_job_id.to_string()}),
    );
    next_id += 1;
    assert_eq!(cancel_failed["state"], "failed");
    assert_eq!(cancel_failed["finished_at"], failed_finished_at);
    assert_eq!(cancel_failed["error"]["code"], "revision_not_found");
    assert!(cancel_failed["result"].is_null());

    // Unknown jobs are structured tool errors.
    let missing_job = Uuid::new_v4().to_string();
    for tool_name in ["job_status", "job_cancel"] {
        let (is_error, payload) = tool_call(
            &mut client,
            json!(next_id),
            tool_name,
            json!({"job_id": missing_job}),
        );
        next_id += 1;
        assert!(is_error, "{tool_name} must fail for unknown job");
        assert_eq!(payload["error"]["code"], "job_not_found");
    }

    // Per-session isolation: a second server process does not see the first job.
    let mut second = spawn_mcp(&data);
    let (second_is_error, second_payload) = tool_call(
        &mut second,
        json!(1),
        "job_status",
        json!({"job_id": job_id.to_string()}),
    );
    assert!(second_is_error);
    assert_eq!(second_payload["error"]["code"], "job_not_found");
    let finished_second = second.finish();
    finished_second.assert_clean_ok(1);

    assert_eq!(manifest_bytes(&data, seeded.project_id), bytes_before);
    assert_eq!(revision_dir_entries(&data, seeded.project_id), Vec::<String>::new());
    assert_eq!(project_dir_count(&data), 1);

    let finished = client.finish();
    // The exact line count varies with polling; validate protocol purity and clean exit.
    assert!(finished.status.success(), "server failed: {:?}", finished.status);
    assert!(finished.stderr.is_empty(), "stderr must stay quiet: {:?}", finished.stderr);
    assert!(!finished.lines.is_empty());
    for line in &finished.lines {
        let value: Value = serde_json::from_str(line).expect("stdout line JSON");
        assert_eq!(value["jsonrpc"], "2.0");
    }
}

// ---------------------------------------------------------------------------
// Test 6: fragmented/concurrent stdio writes, CRLF, blank lines, EOF exit
// ---------------------------------------------------------------------------

#[tokio::test]
async fn concurrent_fragmented_stdio_requests_blank_lines_crlf_and_clean_eof() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data = temp.path().join("data");
    let workspace = temp.path().join("工作区");
    fs::create_dir_all(&workspace).expect("workspace dir");
    let mut client = spawn_mcp(&data);
    let folder = workspace.to_str().expect("utf8 workspace").to_string();

    // Initialize split in the middle of UTF-8 JSON bytes.
    let initialize = request(
        json!(1),
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "测试客户端", "version": "0"}
        }),
    );
    let init_text = serde_json::to_string(&initialize).expect("serialize init");
    let init_bytes = init_text.as_bytes();
    let split = init_bytes.len() / 2;
    {
        let stdin = client.stdin.as_mut().expect("stdin");
        stdin.write_all(&init_bytes[..split]).expect("write fragment 1");
        stdin.flush().expect("flush fragment 1");
    }
    tokio::task::yield_now().await;
    {
        let stdin = client.stdin.as_mut().expect("stdin");
        stdin.write_all(&init_bytes[split..]).expect("write fragment 2");
        stdin.write_all(b"\n").expect("write newline");
        stdin.flush().expect("flush rest");
    }
    let init_response = client.recv();
    assert_eq!(init_response["id"], json!(1));
    assert_eq!(init_response["result"]["protocolVersion"], "2025-03-26");

    // Multiple requests written in one write.
    let mut batch = String::new();
    batch.push_str(&serde_json::to_string(&request(json!(10), "ping", json!({}))).unwrap());
    batch.push('\n');
    batch.push_str(&serde_json::to_string(&request(json!(11), "tools/list", json!({}))).unwrap());
    batch.push('\n');
    batch.push_str(&serde_json::to_string(&request(json!(12), "ping", json!({}))).unwrap());
    batch.push('\n');
    client.send_raw(batch.as_bytes());
    let mut batch_ids = HashSet::new();
    for _ in 0..3 {
        let response = client.recv();
        assert!(response.get("result").is_some(), "unexpected batch error: {response}");
        let id = response["id"].as_i64().expect("numeric id");
        batch_ids.insert(id);
    }
    assert_eq!(batch_ids, HashSet::from([10, 11, 12]));

    // Concurrent tool calls: two project_open calls + ping in one batch.
    let mut concurrent = String::new();
    for id in [20, 21] {
        let open = request(
            json!(id),
            "tools/call",
            json!({"name": "project_open", "arguments": {"folder": folder}}),
        );
        concurrent.push_str(&serde_json::to_string(&open).unwrap());
        concurrent.push('\n');
    }
    concurrent.push_str(&serde_json::to_string(&request(json!(22), "ping", json!({}))).unwrap());
    concurrent.push('\n');
    client.send_raw(concurrent.as_bytes());
    let mut open_results: Vec<Value> = Vec::new();
    let mut saw_ping = false;
    for _ in 0..3 {
        let response = client.recv();
        assert!(response.get("result").is_some(), "concurrent call error: {response}");
        match response["id"].as_i64().expect("id") {
            22 => {
                assert_eq!(response["result"], json!({}));
                saw_ping = true;
            }
            20 | 21 => {
                let (is_error, payload) = parse_tool_result(&response);
                assert!(!is_error, "project_open failed concurrently: {payload}");
                open_results.push(payload);
            }
            other => panic!("unexpected concurrent response id {other}"),
        }
    }
    assert!(saw_ping);
    assert_eq!(open_results.len(), 2);
    let first = &open_results[0];
    let second = &open_results[1];
    assert_eq!(first["project"]["id"], second["project"]["id"]);
    let created_flags: HashSet<bool> = open_results
        .iter()
        .map(|payload| payload["project"]["created"].as_bool().expect("created bool"))
        .collect();
    assert_eq!(created_flags, HashSet::from([true, false]));
    let project_id = Uuid::parse_str(first["project"]["id"].as_str().unwrap()).expect("uuid");
    assert_eq!(project_dir_count(&data), 1);
    assert_eq!(fs::read(manifest_path(&data, project_id)).expect("manifest").len() > 0, true);

    // CRLF line ending is accepted.
    client.send_raw(format!("{}\r\n", request(json!(23), "ping", json!({}))).as_bytes());
    let crlf = client.recv();
    assert_eq!(crlf["id"], json!(23));

    // Blank/whitespace lines produce no responses.
    client.send_raw(b"\n\r\n   \n");
    let after_blank = rpc_call(&mut client, json!(24), "ping", json!({}));
    assert_eq!(after_blank["result"], json!({}));

    let finished = client.finish();
    // init + batch(3) + concurrent(3) + CRLF + blank-followup ping = 9
    finished.assert_clean_ok(9);
}

// ---------------------------------------------------------------------------
// In-process duplex client + injected slow handler for cancellation/jobs
// ---------------------------------------------------------------------------

struct AsyncClient {
    writer: tokio::io::DuplexStream,
    reader: AsyncBufReader<tokio::io::DuplexStream>,
}

impl AsyncClient {
    async fn send_value(&mut self, value: &Value) {
        let mut line = serde_json::to_vec(value).expect("serialize");
        line.push(b'\n');
        self.send_raw(&line).await;
    }

    async fn send_raw(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).await.expect("write duplex");
        self.writer.flush().await.expect("flush duplex");
    }

    async fn recv(&mut self) -> Value {
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(5), self.reader.read_line(&mut line))
            .await
            .expect("timeout waiting for in-process MCP line")
            .expect("read in-process MCP line");
        assert!(read > 0, "unexpected EOF from in-process MCP server");
        serde_json::from_str(line.trim_end()).unwrap_or_else(|error| {
            panic!("in-process MCP line is not JSON ({error}): {line:?}")
        })
    }
}

fn start_in_process(
    server: std::sync::Arc<McpServer>,
) -> (
    AsyncClient,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let (client_writer, server_reader) = tokio::io::duplex(64 * 1024);
    let (server_writer, client_reader) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(async move { server.serve(server_reader, server_writer, false).await });
    let client = AsyncClient { writer: client_writer, reader: AsyncBufReader::new(client_reader) };
    (client, handle)
}

async fn async_rpc_call(client: &mut AsyncClient, id: Value, method: &str, params: Value) -> Value {
    client.send_value(&request(id.clone(), method, params)).await;
    let response = client.recv().await;
    assert_eq!(response["jsonrpc"], "2.0");
    assert_eq!(response["id"], id, "unexpected in-process response id: {response}");
    response
}

async fn async_tool_call(
    client: &mut AsyncClient,
    id: Value,
    name: &str,
    arguments: Value,
) -> (bool, Value) {
    let response = async_rpc_call(client, id, "tools/call", json!({"name": name, "arguments": arguments})).await;
    assert!(response.get("error").is_none(), "expected tool result, got error: {response}");
    parse_tool_result(&response)
}

async fn async_poll_job_until_terminal(client: &mut AsyncClient, next_id: &mut u64, job_id: &str) -> Value {
    for _ in 0..200 {
        let id = json!(*next_id);
        *next_id += 1;
        let (is_error, payload) = async_tool_call(client, id, "job_status", json!({"job_id": job_id})).await;
        assert!(!is_error, "job_status failed: {payload}");
        assert_eq!(payload["job_id"], job_id);
        if matches!(payload["state"].as_str(), Some("completed" | "failed" | "cancelled")) {
            return payload;
        }
        assert!(payload["finished_at"].is_null(), "active job must not have finished_at: {payload}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("job {job_id} did not reach terminal state");
}

async fn async_wait_in_flight(server: &std::sync::Arc<McpServer>, expected: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while server.in_flight_count() != expected && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        server.in_flight_count(),
        expected,
        "unexpected in-flight count; expected {expected}"
    );
}

struct SlowHandler {
    started: tokio::sync::mpsc::UnboundedSender<String>,
    cancelled: tokio::sync::mpsc::UnboundedSender<String>,
}

impl ToolHandler for SlowHandler {
    fn call<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> ToolFuture<'a> {
        let started = self.started.clone();
        let cancelled = self.cancelled.clone();
        Box::pin(async move {
            match call {
                ToolCall::InspectProject { .. } => {
                    let _ = started.send("inspect".into());
                    cancel.cancelled().await;
                    let _ = cancelled.send("inspect".into());
                    Err(ToolError::cancelled())
                }
                ToolCall::ExportTimeline { job, .. } => {
                    assert!(!job, "server must strip jobs before invoking the handler");
                    let _ = started.send("export".into());
                    cancel.cancelled().await;
                    let _ = cancelled.send("export".into());
                    Err(ToolError::cancelled())
                }
                other => Err(ToolError::new("unexpected", format!("unexpected tool call: {other:?}"))),
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Test 7: request cancellation with injected slow handler
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notifications_cancelled_cancels_inflight_request_without_leak_or_response() {
    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (cancelled_tx, mut cancelled_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let handler = std::sync::Arc::new(SlowHandler { started: started_tx, cancelled: cancelled_tx });
    let server = std::sync::Arc::new(McpServer::with_handler(handler));
    let (mut client, handle) = start_in_process(server.clone());

    let init = async_rpc_call(
        &mut client,
        json!(1),
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "slow", "version": "0"}}),
    )
    .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "cutline");

    client
        .send_value(&request(
            json!(10),
            "tools/call",
            json!({"name": "inspect_project", "arguments": {"folder": "/slow"}}),
        ))
        .await;
    let started = tokio::time::timeout(Duration::from_secs(5), started_rx.recv())
        .await
        .expect("timeout waiting for slow handler start")
        .expect("started message");
    assert_eq!(started, "inspect");
    assert_eq!(server.in_flight_count(), 1, "slow request should be registered in-flight");

    // A second in-flight request (ping) still gets a response while the slow one is blocked.
    let ping = async_rpc_call(&mut client, json!(11), "ping", json!({})).await;
    assert_eq!(ping["result"], json!({}));

    // Cancel request id 10 via notification; no direct response is expected.
    client
        .send_value(&notification(
            "notifications/cancelled",
            json!({"requestId": 10, "reason": "test cancel"}),
        ))
        .await;
    let cancelled = tokio::time::timeout(Duration::from_secs(5), cancelled_rx.recv())
        .await
        .expect("timeout waiting for handler cancellation")
        .expect("cancelled message");
    assert_eq!(cancelled, "inspect");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while server.in_flight_count() != 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(server.in_flight_count(), 0, "cancelled request must not leak in-flight state");

    // Unknown cancellation ids and unknown notifications are ignored.
    client
        .send_value(&notification("notifications/cancelled", json!({"requestId": 9999})))
        .await;
    client
        .send_value(&notification("unknown/notification", json!({"x": 1})))
        .await;

    // If a response for id 10 had been emitted, this would receive it first and fail.
    let after = async_rpc_call(&mut client, json!(12), "ping", json!({})).await;
    assert_eq!(after["result"], json!({}));
    let after_unknown = async_rpc_call(&mut client, json!(13), "ping", json!({})).await;
    assert_eq!(after_unknown["result"], json!({}));

    drop(client);
    let served = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("timeout awaiting server EOF")
        .expect("server join");
    assert!(served.is_ok(), "server should exit cleanly on EOF: {served:?}");
    assert_eq!(server.in_flight_count(), 0);
}

// ---------------------------------------------------------------------------
// Test 8: job status/cancel deterministic with injected slow job
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_status_cancel_idempotency_and_unknown_job_with_injected_slow_job() {
    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (cancelled_tx, mut cancelled_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let handler = std::sync::Arc::new(SlowHandler { started: started_tx, cancelled: cancelled_tx });
    let server = std::sync::Arc::new(McpServer::with_handler(handler));
    let (mut client, handle) = start_in_process(server.clone());

    let init = async_rpc_call(&mut client, json!(1), "initialize", json!({"protocolVersion": "2025-06-18"})).await;
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");

    let (is_error, initial) = async_tool_call(
        &mut client,
        json!(20),
        "export_timeline",
        json!({"folder": "/slow", "format": "srt", "job": true}),
    )
    .await;
    assert!(!is_error, "job submission should succeed: {initial}");
    assert_eq!(initial["ok"], true);
    assert_eq!(initial["command"], "export.timeline");
    assert_eq!(initial["tool"], "export_timeline");
    let job_id = initial["job_id"].as_str().expect("job_id").to_string();
    Uuid::parse_str(&job_id).expect("job id must be UUID");
    let initial_state = initial["state"].as_str().expect("state");
    assert!(matches!(initial_state, "queued" | "running"), "unexpected state: {initial}");
    assert!(initial["created_at"].is_u64());
    assert!(initial["result"].is_null());
    assert!(initial["error"].is_null());

    let started = tokio::time::timeout(Duration::from_secs(5), started_rx.recv())
        .await
        .expect("timeout waiting for slow job start")
        .expect("started message");
    assert_eq!(started, "export");

    let (is_error, status) = async_tool_call(
        &mut client,
        json!(21),
        "job_status",
        json!({"job_id": job_id}),
    )
    .await;
    assert!(!is_error);
    assert_eq!(status["ok"], true);
    assert_eq!(status["command"], "job.status");
    assert_eq!(status["job_id"], job_id);
    assert_eq!(status["state"], "running");
    assert!(status["started_at"].is_u64());
    assert!(status["finished_at"].is_null());
    assert!(status["result"].is_null());
    assert!(status["error"].is_null());

    let (is_error, cancelled) = async_tool_call(
        &mut client,
        json!(22),
        "job_cancel",
        json!({"job_id": job_id}),
    )
    .await;
    assert!(!is_error);
    assert_eq!(cancelled["ok"], true);
    assert_eq!(cancelled["command"], "job.cancel");
    assert_eq!(cancelled["state"], "cancelled");
    let finished_at = cancelled["finished_at"].clone();
    assert!(finished_at.is_u64());
    assert!(cancelled["result"].is_null());
    assert!(cancelled["error"].is_null());

    let observed = tokio::time::timeout(Duration::from_secs(5), cancelled_rx.recv())
        .await
        .expect("timeout waiting for job cancellation")
        .expect("cancelled message");
    assert_eq!(observed, "export");

    let (_, repeat_cancel) = async_tool_call(
        &mut client,
        json!(23),
        "job_cancel",
        json!({"job_id": job_id}),
    )
    .await;
    assert_eq!(repeat_cancel["state"], "cancelled");
    assert_eq!(repeat_cancel["finished_at"], finished_at);
    assert!(repeat_cancel["result"].is_null());
    assert!(repeat_cancel["error"].is_null());

    let (_, status_after) = async_tool_call(
        &mut client,
        json!(24),
        "job_status",
        json!({"job_id": job_id}),
    )
    .await;
    assert_eq!(status_after["state"], "cancelled");
    assert_eq!(status_after["finished_at"], finished_at);
    assert!(status_after["result"].is_null());
    assert!(status_after["error"].is_null());

    let missing_job = Uuid::new_v4().to_string();
    for (index, tool_name) in ["job_status", "job_cancel"].into_iter().enumerate() {
        let (is_error, payload) = async_tool_call(
            &mut client,
            json!(25 + index),
            tool_name,
            json!({"job_id": missing_job}),
        )
        .await;
        assert!(is_error);
        assert_eq!(payload["error"]["code"], "job_not_found");
    }

    // Server remains usable after job cancellation.
    let ping = async_rpc_call(&mut client, json!(27), "ping", json!({})).await;
    assert_eq!(ping["result"], json!({}));
    assert_eq!(server.in_flight_count(), 0);

    drop(client);
    let served = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("timeout awaiting server EOF")
        .expect("server join");
    assert!(served.is_ok(), "server should exit cleanly on EOF: {served:?}");
}

// ---------------------------------------------------------------------------
// Test 9: Codex plugin scaffolding JSON/SKILL + wrapper smoke
// ---------------------------------------------------------------------------

#[test]
fn codex_plugin_scaffold_files_are_valid_and_consistent() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("integrations/codex");
    let marketplace_path = root.join(".agents/plugins/marketplace.json");
    let marketplace: Value =
        serde_json::from_slice(&fs::read(&marketplace_path).expect("read marketplace.json"))
            .expect("valid marketplace JSON");
    assert_eq!(marketplace["name"], "cutline-local");
    let plugins = marketplace["plugins"].as_array().expect("marketplace plugins");
    assert_eq!(plugins.len(), 1);
    assert_eq!(plugins[0]["name"], "cutline");
    assert_eq!(plugins[0]["source"]["source"], "local");
    let plugin_rel = plugins[0]["source"]["path"].as_str().expect("plugin path");
    assert_eq!(plugin_rel, "./plugins/cutline");
    let plugin_root = root.join(plugin_rel.trim_start_matches("./"));
    assert!(plugin_root.join(".codex-plugin/plugin.json").is_file());

    let plugin: Value =
        serde_json::from_slice(&fs::read(plugin_root.join(".codex-plugin/plugin.json")).expect("plugin.json"))
            .expect("valid plugin JSON");
    assert_eq!(plugin["name"], "cutline");
    assert_eq!(plugin["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(plugin["skills"], "./skills/");
    assert_eq!(plugin["mcpServers"], "./.mcp.json");
    assert_eq!(plugin["interface"]["displayName"], "Cutline");
    assert!(plugin["description"].as_str().is_some_and(|text| !text.is_empty()));
    let capabilities: Vec<&str> = plugin["interface"]["capabilities"]
        .as_array()
        .expect("capabilities")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(capabilities.contains(&"Read"));
    assert!(
        capabilities.contains(&"Write"),
        "project_open writes/syncs project and media, so plugin must not claim read-only"
    );
    assert!(
        plugin["interface"]["longDescription"]
            .as_str()
            .is_some_and(|text| text.contains("project_task"))
    );
    assert!(
        plugin["interface"]["longDescription"]
            .as_str()
            .is_some_and(|text| text.contains("project_open creates/binds"))
    );

    let mcp: Value =
        serde_json::from_slice(&fs::read(plugin_root.join(".mcp.json")).expect("mcp json"))
            .expect("valid .mcp.json");
    let server = &mcp["mcpServers"]["cutline"];
    assert_eq!(server["command"], "./bin/cutline-mcp");
    assert_eq!(server["args"], json!(["mcp", "serve"]));
    assert_eq!(server["cwd"], ".");
    let env_vars: Vec<&str> = server["env_vars"]
        .as_array()
        .expect("env_vars")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(env_vars.contains(&"CUTLINE_DATA"));
    assert!(env_vars.contains(&"CUTLINE_BIN"));
    assert!(env_vars.contains(&"PATH"));

    let wrapper = plugin_root.join("bin/cutline-mcp");
    assert!(wrapper.is_file(), "wrapper missing");
    let wrapper_text = fs::read_to_string(&wrapper).expect("read wrapper");
    assert!(wrapper_text.starts_with("#!/bin/sh"));
    assert!(wrapper_text.contains("CUTLINE_BIN"));
    assert!(wrapper_text.contains("target/debug/cutline"));
    assert!(wrapper_text.contains("target/release/cutline"));
    assert!(wrapper_text.contains("exec \"$cutline_bin\" \"$@\""));
    assert!(!wrapper_text.contains("/Users/"));

    let skill = plugin_root.join("skills/cutline/SKILL.md");
    let skill_text = fs::read_to_string(&skill).expect("read SKILL.md");
    assert!(skill_text.starts_with("---\nname: cutline\n"));
    for needle in [
        "project_open",
        "project_locate",
        "inspect_project",
        "export_timeline",
        "job_status",
        "job_cancel",
        "Final Cut Pro",
    ] {
        assert!(skill_text.contains(needle), "SKILL.md missing {needle}");
    }
    assert!(skill_text.contains("没有") || skill_text.contains("尚未"));
    assert!(skill_text.contains("不是纯只读"));
    assert!(skill_text.contains("import_media"));
    let readme = fs::read_to_string(root.join("README.md")).expect("read README");
    assert!(readme.contains("plugins/cache/cutline-local/cutline/"));
    assert!(readme.contains("CUTLINE_BIN=/abs/path/to/cutline"));
    assert!(readme.contains("PATH"));
    assert!(wrapper_text.contains("安装态") && wrapper_text.contains("CODEX_HOME"));
    assert!(root.join("README.md").is_file());
}

#[cfg(unix)]
#[tokio::test]
async fn codex_wrapper_starts_stdio_mcp_server_with_cutline_bin() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let wrapper = root.join("integrations/codex/plugins/cutline/bin/cutline-mcp");
    let metadata = fs::metadata(&wrapper).expect("wrapper metadata");
    use std::os::unix::fs::PermissionsExt as _;
    assert_ne!(metadata.permissions().mode() & 0o111, 0, "wrapper must be executable");

    let temp = tempfile::tempdir().expect("tempdir");
    let data = temp.path().join("data");
    let mut command = Command::new(&wrapper);
    command.args(["mcp", "serve", "--data"]).arg(&data);
    command.env_remove("CUTLINE_URL").env_remove("CUTLINE_INTERNAL_TOKEN").env_remove("CUTLINE_PROJECT_ID");
    command.env_remove("CUTLINE_DATA");
    command.env("CUTLINE_BIN", env!("CARGO_BIN_EXE_cutline"));
    let mut client = StdioClient::spawn(command);
    let response = rpc_call(
        &mut client,
        json!(1),
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "wrapper", "version": "0"}}),
    );
    assert_eq!(response["result"]["serverInfo"]["name"], "cutline");
    let finished = client.finish();
    finished.assert_clean_ok(1);
}

#[tokio::test]
async fn mcp_server_uses_cutline_data_env_then_default_data_and_verbose_only_affects_stderr() {
    let temp = tempfile::tempdir().expect("tempdir");
    let ws_env = temp.path().join("ws-env");
    let ws_default = temp.path().join("ws-default");
    fs::create_dir_all(&ws_env).expect("ws env");
    fs::create_dir_all(&ws_default).expect("ws default");
    let cwd = temp.path().join("cwd");
    fs::create_dir_all(&cwd).expect("cwd");
    let selected_data = temp.path().join("selected-data");

    let mut command = clean_command();
    command.args(["mcp", "serve"]).current_dir(&cwd).env("CUTLINE_DATA", &selected_data);
    let mut client = StdioClient::spawn(command);
    let (is_error, opened) = tool_call(
        &mut client,
        json!(1),
        "project_open",
        json!({"folder": ws_env.to_str().unwrap()}),
    );
    assert!(!is_error, "open failed: {opened}");
    assert_eq!(
        opened["data_dir"],
        json!(selected_data.canonicalize().expect("canon selected data"))
    );
    assert!(!cwd.join("data").exists(), "CUTLINE_DATA must win over ./data");
    let finished = client.finish();
    finished.assert_clean_ok(1);

    // No --data and no CUTLINE_DATA -> ./data relative to server working directory.
    let mut command = clean_command();
    command.args(["mcp", "serve"]).current_dir(&cwd);
    let mut client = StdioClient::spawn(command);
    let (is_error, opened_default) = tool_call(
        &mut client,
        json!(1),
        "project_open",
        json!({"folder": ws_default.to_str().unwrap()}),
    );
    assert!(!is_error, "default open failed: {opened_default}");
    assert_eq!(
        opened_default["data_dir"],
        json!(cwd.join("data").canonicalize().expect("canon default data"))
    );
    let finished = client.finish();
    finished.assert_clean_ok(1);

    // --verbose logs on stderr only; stdout stays pure protocol JSON.
    let data = temp.path().join("verbose-data");
    let mut command = clean_command();
    command.args(["mcp", "serve", "--data"]).arg(&data).arg("--verbose");
    let mut client = StdioClient::spawn(command);
    let init = rpc_call(
        &mut client,
        json!(1),
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "v", "version": "0"}}),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "cutline");
    let ping = rpc_call(&mut client, json!(2), "ping", json!({}));
    assert_eq!(ping["result"], json!({}));
    let finished = client.finish();
    assert!(finished.status.success());
    assert_eq!(finished.lines.len(), 2, "stdout must contain only the two responses: {:?}", finished.lines);
    for line in &finished.lines {
        let value: Value = serde_json::from_str(line).expect("verbose mode stdout line JSON");
        assert_eq!(value["jsonrpc"], "2.0");
    }
    assert!(finished.stderr.contains("Cutline MCP server ready"), "stderr={:?}", finished.stderr);
    assert!(finished.stderr.contains("Cutline MCP request: initialize"), "stderr={:?}", finished.stderr);
    assert!(finished.stderr.contains("Cutline MCP server stopped"), "stderr={:?}", finished.stderr);
    for line in &finished.lines {
        assert!(!line.contains("Cutline MCP"), "logs must not leak to stdout: {line}");
    }
}

// ---------------------------------------------------------------------------
// Test 10: CLI help/usage behavior and preserved legacy help
// ---------------------------------------------------------------------------

fn run_cli(args: &[&str]) -> (Option<i32>, String, String) {
    let mut command = clean_command();
    command.args(args);
    let output = command.output().expect("run cutline CLI");
    (
        output.status.code(),
        String::from_utf8(output.stdout).expect("utf8 stdout"),
        String::from_utf8(output.stderr).expect("utf8 stderr"),
    )
}

#[test]
fn mcp_cli_help_errors_and_legacy_help_behaviour() {
    let (code, stdout, stderr) = run_cli(&["mcp", "--help"]);
    assert_eq!(code, Some(0));
    assert!(stderr.is_empty());
    assert!(stdout.contains("cutline mcp serve [--data <dir>] [--verbose]"));
    assert!(stdout.contains("stdout carries only protocol JSON"));
    assert!(stdout.contains("silent unless --verbose"));
    assert!(stdout.contains("2025-03-26") && stdout.contains("2024-11-05") && stdout.contains("2025-06-18"));
    assert!(stdout.contains("not pure read-only"));
    assert!(stdout.contains("explicit null is\n  rejected with -32602") || stdout.contains("explicit null"));
    for needle in [
        "2 MiB",
        "32 MiB",
        "8 MiB",
        "64 jobs",
        "result_too_large",
        "job_limit_exceeded",
        "not including the trailing newline",
        "project_task",
        "no arbitrary shell",
        "Final Cut Pro",
        "not been validated by importing into Final Cut Pro",
        "speech_index_build",
        "speech_index",
        "speech_analyze",
        "speech_candidates",
        "apply_pause_candidate",
        "speech_review",
        "speech_audition",
        "speech_preview_retry",
        "cutline.speech.v1",
    ] {
        assert!(stdout.contains(needle), "mcp help missing {needle}");
    }
    for tool in [
        "project_open",
        "project_locate",
        "inspect_project",
        "export_timeline",
        "project_task",
        "job_status",
        "job_cancel",
    ] {
        assert!(stdout.contains(tool), "mcp help missing {tool}");
    }
    assert!(
        !stdout.contains("Import, transcription, editing, previews, cover/audio helpers"),
        "stale misleading help text remains"
    );
    assert!(
        !stdout.contains("authorized project open/locate, read-only inspect"),
        "stale read-only project open wording remains"
    );

    let (code, stdout, stderr) = run_cli(&["--help"]);
    assert_eq!(code, Some(0));
    assert!(stderr.is_empty());
    for needle in [
        "cutline [workspace_folder] [--open] [--desktop]",
        "cutline tool <tool_name> ['<json_args>']",
        "cutline project open <folder> [--data <dir>]",
        "cutline inspect <folder> [--data <dir>]",
        "cutline mcp serve [--data <dir>] [--verbose]",
    ] {
        assert!(stdout.contains(needle), "--help missing {needle}");
    }

    for args in [
        vec!["mcp"],
        vec!["mcp", "bogus"],
        vec!["mcp", "serve", "--bogus"],
        vec!["mcp", "serve", "--data"],
        vec!["mcp", "serve", "--data", ""],
        vec!["mcp", "serve", "--data", "x", "--data", "y"],
    ] {
        let (code, stdout, stderr) = run_cli(&args);
        assert_eq!(code, Some(2), "args={args:?} stderr={stderr}");
        assert!(stdout.is_empty(), "args={args:?} stdout={stdout}");
        let raw = stderr.strip_suffix('\n').expect("stderr ends with newline");
        assert!(!raw.contains('\n'), "stderr must be one JSON line: {stderr:?}");
        let value: Value = serde_json::from_str(raw).expect("stderr JSON");
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "invalid_arguments");
        assert!(value["error"]["message"].as_str().is_some_and(|message| !message.is_empty()));
    }
}

// ---------------------------------------------------------------------------
// T09-B rework regressions: invalid notifications, batches, panic/EOF,
// resource limits, media diagnostics, null/version boundaries
// ---------------------------------------------------------------------------

#[tokio::test]
async fn malformed_notifications_never_emit_responses_real_stdio() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data = temp.path().join("data");
    let mut client = spawn_mcp(&data);
    for raw in [
        r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":[]}"#,
        r#"{"jsonrpc":"2.0","method":"unknown/notify","params":[]}"#,
        "{}",
        r#"{"jsonrpc":"1.0","method":"x"}"#,
        r#"{"jsonrpc":"2.0","method":7}"#,
    ] {
        client.send_line(raw);
    }
    // The very next stdout line must be the response to this ping (id 1), not
    // any error emitted for the malformed id-less notifications above.
    let ping = rpc_call(&mut client, json!(1), "ping", json!({}));
    assert_eq!(ping["result"], json!({}));
    let finished = client.finish();
    finished.assert_clean_ok(1);
    assert!(!data.exists());
}

#[tokio::test]
async fn batch_arrays_gated_by_negotiated_protocol_version_real_stdio() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data = temp.path().join("data");
    let mut client = spawn_mcp(&data);

    // Uninitialized: arrays are rejected with a single -32600 id null line.
    client.send_value(&json!([request(json!(1), "ping", json!({}))]));
    let response = client.recv();
    assert_rpc_error(&response, -32600, &Value::Null);
    client.send_line("[]");
    let response = client.recv();
    assert_rpc_error(&response, -32600, &Value::Null);
    client.send_line("42");
    let response = client.recv();
    assert_rpc_error(&response, -32600, &Value::Null);

    let init = rpc_call(
        &mut client,
        json!(2),
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "batch", "version": "0"}}),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    client.send_value(&json!([request(json!(10), "ping", json!({}))]));
    let response = client.recv();
    assert_rpc_error(&response, -32600, &Value::Null);

    // 2025-03-26 supports non-empty batches.
    let init = rpc_call(
        &mut client,
        json!(3),
        "initialize",
        json!({"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "batch", "version": "0"}}),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");

    // Invalid items (scalar + nested array) produce errors alongside the valid request.
    client.send_value(&json!([1, request(json!(30), "ping", json!({})), []]));
    let batch = client.recv();
    let items = batch.as_array().expect("batch response must be one JSON array");
    assert_eq!(items.len(), 3, "unexpected batch response: {items:?}");
    assert_eq!(
        items.iter().filter(|item| item["id"] == json!(30) && item["result"] == json!({})).count(),
        1
    );
    assert_eq!(
        items
            .iter()
            .filter(|item| item["id"].is_null() && item["error"]["code"] == json!(-32600))
            .count(),
        2
    );
    for item in items {
        assert_eq!(item["jsonrpc"], "2.0");
    }

    // Mixed batch: notifications (valid and malformed id-less) emit no items.
    client.send_value(&json!([
        request(json!(31), "ping", json!({})),
        notification("notifications/initialized", json!({})),
        {"jsonrpc": "2.0", "method": "unknown/notify", "params": []},
        {"jsonrpc": "2.0", "method": 7}
    ]));
    let batch = client.recv();
    let items = batch.as_array().expect("mixed batch array");
    assert_eq!(items.len(), 1, "notifications must not produce batch items: {items:?}");
    assert_eq!(items[0]["id"], json!(31));
    assert_eq!(items[0]["result"], json!({}));

    // Notification-only batch produces no output at all; following ping gets its own response.
    client.send_value(&json!([
        notification("notifications/initialized", json!({})),
        {"jsonrpc": "2.0", "method": "unknown/notify", "params": []}
    ]));
    let ping = rpc_call(&mut client, json!(32), "ping", json!({}));
    assert_eq!(ping["result"], json!({}));

    // Duplicate ids in one batch: first request runs, second gets -32600 with that id.
    client.send_value(&json!([
        request(json!(33), "ping", json!({})),
        request(json!(33), "ping", json!({}))
    ]));
    let batch = client.recv();
    let items = batch.as_array().expect("duplicate-id batch array");
    assert_eq!(items.len(), 2, "unexpected duplicate-id batch: {items:?}");
    assert_eq!(
        items.iter().filter(|item| item["id"] == json!(33) && item["result"] == json!({})).count(),
        1
    );
    assert_eq!(
        items
            .iter()
            .filter(|item| item["id"] == json!(33) && item["error"]["code"] == json!(-32600))
            .count(),
        1
    );

    // Empty batch after negotiation is a single -32600 object, not an array.
    client.send_line("[]");
    let response = client.recv();
    assert_rpc_error(&response, -32600, &Value::Null);

    // Malformed request with id inside batch gets -32602 in the response array.
    client.send_value(&json!([request(json!(34), "ping", json!([]))]));
    let batch = client.recv();
    let items = batch.as_array().expect("invalid-params batch array");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], json!(34));
    assert_eq!(items[0]["error"]["code"], json!(-32602));

    // Batch with only a malformed notification emits nothing.
    client.send_value(&json!([{"jsonrpc": "2.0", "method": "unknown/notify", "params": []}]));
    let ping = rpc_call(&mut client, json!(35), "ping", json!({}));
    assert_eq!(ping["result"], json!({}));

    // 2024-11-05 also supports batch arrays.
    let init = rpc_call(
        &mut client,
        json!(4),
        "initialize",
        json!({"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "batch", "version": "0"}}),
    );
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    client.send_value(&json!([request(json!(40), "ping", json!({}))]));
    let batch = client.recv();
    let items = batch.as_array().expect("legacy batch array");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], json!(40));
    assert_eq!(items[0]["result"], json!({}));

    // Unknown requested version negotiates to 2025-06-18, which rejects arrays.
    let init = rpc_call(
        &mut client,
        json!(5),
        "initialize",
        json!({"protocolVersion": "1999-01-01", "capabilities": {}, "clientInfo": {"name": "batch", "version": "0"}}),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    client.send_value(&json!([request(json!(50), "ping", json!({}))]));
    let response = client.recv();
    assert_rpc_error(&response, -32600, &Value::Null);

    let finished = client.finish();
    // 3 pre-init errors + init + batch reject + init + 5 array responses + 2 pings
    // + init + array + init + batch reject = 17 lines.
    finished.assert_clean_ok(17);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_cancellation_is_ordered_and_suppresses_cancelled_item() {
    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (cancelled_tx, mut cancelled_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let handler = std::sync::Arc::new(SlowHandler { started: started_tx, cancelled: cancelled_tx });
    let server = std::sync::Arc::new(McpServer::with_handler(handler));
    let (mut client, handle) = start_in_process(server.clone());
    let init = async_rpc_call(
        &mut client,
        json!(1),
        "initialize",
        json!({"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "batch-cancel", "version": "0"}}),
    )
    .await;
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");

    client
        .send_value(&json!([
            request(json!(10), "tools/call", json!({"name": "inspect_project", "arguments": {"folder": "/slow"}})),
            notification("notifications/cancelled", json!({"requestId": 10, "reason": "in-batch cancel"})),
            request(json!(11), "ping", json!({}))
        ]))
        .await;

    let started = tokio::time::timeout(Duration::from_secs(5), started_rx.recv())
        .await
        .expect("timeout waiting for cancelled batch handler start")
        .expect("started");
    assert_eq!(started, "inspect");
    let cancelled = tokio::time::timeout(Duration::from_secs(5), cancelled_rx.recv())
        .await
        .expect("timeout waiting for cancelled batch handler")
        .expect("cancelled");
    assert_eq!(cancelled, "inspect");

    let batch = tokio::time::timeout(Duration::from_secs(5), client.recv())
        .await
        .expect("timeout waiting for batch response");
    let items = batch.as_array().expect("batch response array");
    assert_eq!(items.len(), 1, "cancelled request must not produce a batch item: {items:?}");
    assert_eq!(items[0]["id"], json!(11));
    assert_eq!(items[0]["result"], json!({}));
    async_wait_in_flight(&server, 0).await;

    let ping = async_rpc_call(&mut client, json!(12), "ping", json!({})).await;
    assert_eq!(ping["result"], json!({}));
    drop(client);
    let served = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("timeout awaiting EOF")
        .expect("server join");
    assert!(served.is_ok(), "server should exit cleanly: {served:?}");
}

struct PanicHandler;

impl ToolHandler for PanicHandler {
    fn call<'a>(&'a self, call: ToolCall, _cancel: CancellationToken) -> ToolFuture<'a> {
        Box::pin(async move {
            match call {
                ToolCall::InspectProject { .. } => panic!("injected inspect handler panic"),
                ToolCall::ExportTimeline { job, .. } => {
                    assert!(!job, "server must strip job flag before handler");
                    panic!("injected export job panic");
                }
                ToolCall::ProjectLocate { .. } => Ok(json!({
                    "ok": true,
                    "command": "project.locate",
                    "project": {},
                    "data_dir": "/tmp"
                })),
                other => Err(ToolError::new("unexpected", format!("unexpected tool call: {other:?}"))),
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handler_panic_cleans_inflight_reuses_id_and_job_panic_becomes_failed() {
    let server = std::sync::Arc::new(McpServer::with_handler(std::sync::Arc::new(PanicHandler)));
    let (mut client, handle) = start_in_process(server.clone());

    let ping = async_rpc_call(&mut client, json!(1), "ping", json!({})).await;
    assert_eq!(ping["result"], json!({}));

    // Handler panic becomes a structured internal error, not a dead connection.
    let response = async_rpc_call(
        &mut client,
        json!(10),
        "tools/call",
        json!({"name": "inspect_project", "arguments": {"folder": "/panic"}}),
    )
    .await;
    assert_rpc_error(&response, -32603, &json!(10));
    async_wait_in_flight(&server, 0).await;

    // Same request id must be reusable after panic cleanup.
    let (is_error, payload) = async_tool_call(
        &mut client,
        json!(10),
        "project_locate",
        json!({"folder": "/reuse"}),
    )
    .await;
    assert!(!is_error, "reused id after panic failed: {payload}");
    assert_eq!(payload["ok"], true);
    let ping = async_rpc_call(&mut client, json!(11), "ping", json!({})).await;
    assert_eq!(ping["result"], json!({}));

    // A panic inside an async job marks it failed with timestamps (never running forever).
    let (is_error, initial) = async_tool_call(
        &mut client,
        json!(12),
        "export_timeline",
        json!({"folder": "/panic", "format": "srt", "job": true}),
    )
    .await;
    assert!(!is_error, "job submission failed: {initial}");
    let job_id = initial["job_id"].as_str().expect("job_id").to_string();
    let mut next_id = 13u64;
    let status = async_poll_job_until_terminal(&mut client, &mut next_id, &job_id).await;
    assert_eq!(status["state"], "failed", "panicking job should fail: {status}");
    assert_eq!(status["error"]["code"], "internal");
    assert!(status["error"]["message"].as_str().is_some_and(|text| !text.is_empty()));
    assert!(status["started_at"].is_u64());
    assert!(status["finished_at"].is_u64());
    assert_eq!(status["result"], Value::Null);
    let finished_at = status["finished_at"].clone();

    let id = json!(next_id);
    next_id += 1;
    let (is_error, cancel_failed) = async_tool_call(
        &mut client,
        id,
        "job_cancel",
        json!({"job_id": job_id}),
    )
    .await;
    assert!(!is_error);
    assert_eq!(cancel_failed["state"], "failed");
    assert_eq!(cancel_failed["finished_at"], finished_at);
    assert_eq!(cancel_failed["error"]["code"], "internal");
    async_wait_in_flight(&server, 0).await;

    let ping = async_rpc_call(&mut client, json!(next_id), "ping", json!({})).await;
    assert_eq!(ping["result"], json!({}));
    drop(client);
    let served = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("timeout awaiting EOF")
        .expect("server join");
    assert!(served.is_ok(), "server should exit cleanly: {served:?}");
}

struct GateHandler {
    gate: std::sync::Arc<tokio::sync::Mutex<()>>,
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
                    assert!(!job, "server must strip job flag before handler");
                    let _guard = gate.lock().await;
                    let _ = job_started.send(());
                    // Hold the gate indefinitely; EOF must abort this job task so the
                    // queued inspect request can acquire the gate and exit promptly.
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eof_aborts_active_job_holding_gate_before_draining_queued_request() {
    let (job_started_tx, mut job_started_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (inspect_done_tx, mut inspect_done_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let handler = std::sync::Arc::new(GateHandler {
        gate: std::sync::Arc::new(tokio::sync::Mutex::new(())),
        job_started: job_started_tx,
        inspect_done: inspect_done_tx,
    });
    let server = std::sync::Arc::new(McpServer::with_handler(handler));
    let (mut client, handle) = start_in_process(server.clone());

    let (is_error, initial) = async_tool_call(
        &mut client,
        json!(1),
        "export_timeline",
        json!({"folder": "/gate", "format": "srt", "job": true}),
    )
    .await;
    assert!(!is_error, "job submission failed: {initial}");
    let job_id = initial["job_id"].as_str().expect("job_id").to_string();
    tokio::time::timeout(Duration::from_secs(2), job_started_rx.recv())
        .await
        .expect("timeout waiting for job to acquire gate")
        .expect("job started");

    // Queue an inspect request while the active job holds the gate.
    client
        .send_value(&request(
            json!(2),
            "tools/call",
            json!({"name": "inspect_project", "arguments": {"folder": "/gate"}}),
        ))
        .await;
    async_wait_in_flight(&server, 1).await;

    let started = tokio::time::Instant::now();
    // Closing stdin must abort the active job (releasing the gate), let the queued
    // request finish, and exit 0 within a short bound.
    drop(client);
    let inspect_done = tokio::time::timeout(Duration::from_secs(2), inspect_done_rx.recv())
        .await
        .expect("queued inspect request did not acquire gate after job abort")
        .expect("inspect done");
    let _ = inspect_done;
    let served = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("EOF did not finish promptly while job held gate")
        .expect("server join");
    assert!(served.is_ok(), "server should exit cleanly: {served:?}");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(server.in_flight_count(), 0);
    let job = server.job_status(&job_id).expect("cancelled job remains queryable");
    assert_eq!(job["state"], "cancelled");
    assert!(job["finished_at"].is_u64());
    assert_eq!(job["result"], Value::Null);
}

#[tokio::test]
async fn input_line_limit_accepts_1mib_and_rejects_oversized_real_stdio() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data = temp.path().join("data");
    let mut client = spawn_mcp(&data);

    let padding = "a".repeat(1024 * 1024 - 512);
    let line = serde_json::to_string(&request(json!(1), "ping", json!({"padding": padding})))
        .expect("serialize ~1MiB ping");
    assert!(line.len() < DEFAULT_MAX_INPUT_LINE_BYTES);
    client.send_line(&line);
    let response = client.recv();
    assert_eq!(response["id"], json!(1));
    assert_eq!(response["result"], json!({}));

    let huge = serde_json::to_string(&request(
        json!(2),
        "ping",
        json!({"padding": "b".repeat(DEFAULT_MAX_INPUT_LINE_BYTES)}),
    ))
    .expect("serialize oversized ping");
    assert!(huge.len() > DEFAULT_MAX_INPUT_LINE_BYTES);
    client.send_line(&huge);
    let oversized = client.recv();
    assert_rpc_error(&oversized, -32600, &Value::Null);
    assert!(oversized["error"]["message"].as_str().unwrap().contains("最大行长"));

    let ping = rpc_call(&mut client, json!(3), "ping", json!({}));
    assert_eq!(ping["result"], json!({}));
    let finished = client.finish();
    finished.assert_clean_ok(3);
}

struct LargeHandler;

impl ToolHandler for LargeHandler {
    fn call<'a>(&'a self, call: ToolCall, _cancel: CancellationToken) -> ToolFuture<'a> {
        Box::pin(async move {
            match call {
                ToolCall::InspectProject { .. } => Ok(json!({
                    "ok": true,
                    "command": "inspect",
                    "blob": "x".repeat(10_000)
                })),
                ToolCall::ProjectLocate { .. } => {
                    Ok(json!({"ok": true, "command": "project.locate"}))
                }
                ToolCall::ExportTimeline { job, .. } => {
                    assert!(!job, "server must strip job flag before handler");
                    Ok(json!({"ok": true, "blob": "y".repeat(4096)}))
                }
                other => Err(ToolError::new("unexpected", format!("unexpected tool call: {other:?}"))),
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transport_limits_bound_input_output_and_job_results() {
    assert_eq!(DEFAULT_MAX_INPUT_LINE_BYTES, 2 * 1024 * 1024);
    assert_eq!(DEFAULT_MAX_OUTPUT_BYTES, 32 * 1024 * 1024);
    assert_eq!(DEFAULT_MAX_JOB_RESULT_BYTES, 8 * 1024 * 1024);
    assert_eq!(DEFAULT_MAX_JOBS, 64);

    let config = TransportConfig {
        max_input_line_bytes: 256,
        max_output_bytes: 2048,
        max_job_result_bytes: 1024,
        max_jobs: 2,
    };
    let server = std::sync::Arc::new(McpServer::with_handler_and_config(
        std::sync::Arc::new(LargeHandler),
        config,
    ));
    let (mut client, handle) = start_in_process(server.clone());

    let ping = async_rpc_call(&mut client, json!(1), "ping", json!({})).await;
    assert_eq!(ping["result"], json!({}));

    let long = serde_json::to_string(&request(json!(2), "ping", json!({"pad": "z".repeat(400)})))
        .expect("serialize long line");
    assert!(long.len() > config.max_input_line_bytes);
    client.send_raw(format!("{long}\n").as_bytes()).await;
    let response = client.recv().await;
    assert_rpc_error(&response, -32600, &Value::Null);
    let ping = async_rpc_call(&mut client, json!(3), "ping", json!({})).await;
    assert_eq!(ping["result"], json!({}));

    // Non-tool response larger than max_output_bytes becomes a structured -32603.
    let response = async_rpc_call(&mut client, json!(4), "tools/list", json!({})).await;
    assert_rpc_error(&response, -32603, &json!(4));
    assert!(response["error"]["message"].as_str().unwrap().contains("最大输出"));

    // Tool result larger than the output budget becomes a structured tool isError.
    let (is_error, payload) = async_tool_call(
        &mut client,
        json!(5),
        "inspect_project",
        json!({"folder": "/large"}),
    )
    .await;
    assert!(is_error);
    assert_eq!(payload["error"]["code"], "result_too_large");

    // Job result larger than max_job_result_bytes fails instead of storing huge data.
    let (is_error, initial) = async_tool_call(
        &mut client,
        json!(6),
        "export_timeline",
        json!({"folder": "/large", "format": "srt", "job": true}),
    )
    .await;
    assert!(!is_error, "job submit failed: {initial}");
    let job_id = initial["job_id"].as_str().expect("job_id").to_string();
    let mut next_id = 7u64;
    let status = async_poll_job_until_terminal(&mut client, &mut next_id, &job_id).await;
    assert_eq!(status["state"], "failed");
    assert_eq!(status["error"]["code"], "result_too_large");
    assert_eq!(status["result"], Value::Null);
    assert!(status["finished_at"].is_u64());

    let ping = async_rpc_call(&mut client, json!(next_id), "ping", json!({})).await;
    assert_eq!(ping["result"], json!({}));
    drop(client);
    let served = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("timeout awaiting EOF")
        .expect("server join");
    assert!(served.is_ok(), "server should exit cleanly: {served:?}");
}

struct JobLimitHandler;

impl ToolHandler for JobLimitHandler {
    fn call<'a>(&'a self, call: ToolCall, cancel: CancellationToken) -> ToolFuture<'a> {
        Box::pin(async move {
            match call {
                ToolCall::ExportTimeline { folder, job, .. } => {
                    assert!(!job, "server must strip job flag before handler");
                    match folder.as_str() {
                        "slow" => {
                            cancel.cancelled().await;
                            Err(ToolError::cancelled())
                        }
                        "large" => Ok(json!({"blob": "x".repeat(4096)})),
                        _ => Ok(json!({"ok": true, "small": true})),
                    }
                }
                other => Err(ToolError::new("unexpected", format!("unexpected tool call: {other:?}"))),
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_table_limit_evicts_oldest_terminal_and_rejects_when_all_active() {
    let config = TransportConfig {
        max_input_line_bytes: 4096,
        max_output_bytes: 8192,
        max_job_result_bytes: 1024,
        max_jobs: 2,
    };
    let server = std::sync::Arc::new(McpServer::with_handler_and_config(
        std::sync::Arc::new(JobLimitHandler),
        config,
    ));
    let (mut client, handle) = start_in_process(server.clone());
    let mut next_id = 1u64;

    async fn submit(
        client: &mut AsyncClient,
        next_id: &mut u64,
        folder: &str,
    ) -> (bool, Value) {
        let id = json!(*next_id);
        *next_id += 1;
        async_tool_call(
            client,
            id,
            "export_timeline",
            json!({"folder": folder, "format": "srt", "job": true}),
        )
        .await
    }

    let (is_error, initial) = submit(&mut client, &mut next_id, "large").await;
    assert!(!is_error);
    let large_id = initial["job_id"].as_str().unwrap().to_string();
    let status = async_poll_job_until_terminal(&mut client, &mut next_id, &large_id).await;
    assert_eq!(status["error"]["code"], "result_too_large");

    let (_, a_initial) = submit(&mut client, &mut next_id, "/a").await;
    let a_id = a_initial["job_id"].as_str().unwrap().to_string();
    let a_status = async_poll_job_until_terminal(&mut client, &mut next_id, &a_id).await;
    assert_eq!(a_status["state"], "completed");

    let (_, b_initial) = submit(&mut client, &mut next_id, "/b").await;
    let b_id = b_initial["job_id"].as_str().unwrap().to_string();
    let b_status = async_poll_job_until_terminal(&mut client, &mut next_id, &b_id).await;
    assert_eq!(b_status["state"], "completed");
    // Oldest terminal (large) was evicted to insert the third job.
    let id = json!(next_id);
    next_id += 1;
    let (is_error, evicted) =
        async_tool_call(&mut client, id, "job_status", json!({"job_id": large_id})).await;
    assert!(is_error);
    assert_eq!(evicted["error"]["code"], "job_not_found");

    let (_, c_initial) = submit(&mut client, &mut next_id, "/c").await;
    let c_id = c_initial["job_id"].as_str().unwrap().to_string();
    let c_status = async_poll_job_until_terminal(&mut client, &mut next_id, &c_id).await;
    assert_eq!(c_status["state"], "completed");
    let id = json!(next_id);
    next_id += 1;
    let (is_error, evicted_a) =
        async_tool_call(&mut client, id, "job_status", json!({"job_id": a_id})).await;
    assert!(is_error);
    assert_eq!(evicted_a["error"]["code"], "job_not_found");
    assert_eq!(server.job_status(&b_id).unwrap()["state"], "completed");
    assert_eq!(server.job_status(&c_id).unwrap()["state"], "completed");

    // Fill both slots with active jobs; the next submission is rejected without
    // evicting active work.
    let (_, slow1) = submit(&mut client, &mut next_id, "slow").await;
    let slow1_id = slow1["job_id"].as_str().unwrap().to_string();
    let (_, slow2) = submit(&mut client, &mut next_id, "slow").await;
    let slow2_id = slow2["job_id"].as_str().unwrap().to_string();
    let (is_error, rejected) = submit(&mut client, &mut next_id, "/rejected").await;
    assert!(is_error, "all-active table must reject new jobs");
    assert_eq!(rejected["error"]["code"], "job_limit_exceeded");
    assert!(server.job_status(&slow1_id).is_some());
    assert!(server.job_status(&slow2_id).is_some());

    for job_id in [&slow1_id, &slow2_id] {
        let id = json!(next_id);
        next_id += 1;
        let (is_error, cancelled) =
            async_tool_call(&mut client, id, "job_cancel", json!({"job_id": job_id})).await;
        assert!(!is_error);
        assert_eq!(cancelled["state"], "cancelled");
    }
    // After cancelling active jobs, a new submission evicts an old terminal entry.
    let (is_error, replacement) = submit(&mut client, &mut next_id, "/replacement").await;
    assert!(!is_error, "terminal eviction should free capacity: {replacement}");
    let replacement_id = replacement["job_id"].as_str().unwrap().to_string();
    let status =
        async_poll_job_until_terminal(&mut client, &mut next_id, &replacement_id).await;
    assert_eq!(status["state"], "completed");

    drop(client);
    let served = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("timeout awaiting EOF")
        .expect("server join");
    assert!(served.is_ok(), "server should exit cleanly: {served:?}");
}

#[tokio::test]
async fn media_workspace_project_open_suppresses_diagnostics_by_default() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("media-ws");
    fs::create_dir_all(&workspace).expect("workspace dir");
    fs::write(workspace.join("broken.mp4"), b"this is not a valid video file").expect("write broken media");
    let folder = workspace.to_str().expect("utf8 workspace").to_string();
    let data = temp.path().join("data");
    let mut client = spawn_mcp(&data);
    let (is_error, opened) = tool_call(
        &mut client,
        json!(1),
        "project_open",
        json!({"folder": folder}),
    );
    assert!(!is_error, "project_open with invalid media should still succeed with skipped issues: {opened}");
    let finished = client.finish();
    // assert_clean_ok asserts stderr is empty even though ffprobe/ffmpeg diagnostics occurred.
    finished.assert_clean_ok(1);

    let verbose_workspace = temp.path().join("verbose-ws");
    fs::create_dir_all(&verbose_workspace).expect("verbose workspace");
    fs::write(verbose_workspace.join("broken.mp4"), b"this is not a valid video file")
        .expect("write broken verbose media");
    let verbose_data = temp.path().join("verbose-data");
    let mut command = clean_command();
    command
        .arg("mcp")
        .arg("serve")
        .arg("--data")
        .arg(&verbose_data)
        .arg("--verbose");
    let mut client = StdioClient::spawn(command);
    let (is_error, opened) = tool_call(
        &mut client,
        json!(1),
        "project_open",
        json!({"folder": verbose_workspace.to_str().unwrap()}),
    );
    assert!(!is_error, "verbose open failed: {opened}");
    let finished = client.finish();
    assert!(finished.status.success(), "verbose server failed: {:?}", finished.status);
    assert_eq!(finished.lines.len(), 1, "stdout must stay pure protocol JSON: {:?}", finished.lines);
    let line: Value = serde_json::from_str(&finished.lines[0]).expect("stdout line JSON");
    assert_eq!(line["jsonrpc"], "2.0");
    assert!(
        finished.stderr.contains("Cutline MCP media diagnostic:"),
        "verbose mode should surface captured media diagnostics on stderr; stderr={:?}",
        finished.stderr
    );
    assert!(finished.stderr.contains("Cutline MCP server ready"));
}

#[tokio::test]
async fn null_optionals_rejected_folder_whitespace_and_version_boundaries() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("ws");
    fs::create_dir_all(&workspace).expect("workspace dir");
    let data = temp.path().join("data");
    let seeded = seed_two_revisions(&data, &workspace).await;
    let bytes_before = manifest_bytes(&data, seeded.project_id);
    let folder = workspace.to_str().expect("utf8 workspace").to_string();
    let mut client = spawn_mcp(&data);
    let mut next_id = 1u64;

    // Explicit null for optional string fields is rejected (-32602), matching schema.
    let null_cases: Vec<(&str, Value)> = vec![
        ("project_open", json!({"folder": null})),
        ("inspect_project", json!({"folder": "/tmp/x", "detail": null})),
        ("inspect_project", json!({"folder": "/tmp/x", "project_id": null})),
        ("inspect_project", json!({"folder": "/tmp/x", "compact": null})),
        ("export_timeline", json!({"folder": "/tmp/x", "format": "srt", "version": null})),
        ("export_timeline", json!({"folder": "/tmp/x", "format": "srt", "project_id": null})),
        ("export_timeline", json!({"folder": "/tmp/x", "format": "srt", "job": null})),
        ("job_status", json!({"job_id": null})),
    ];
    for (name, arguments) in null_cases {
        let id = json!(next_id);
        next_id += 1;
        let response = rpc_call(
            &mut client,
            id.clone(),
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        );
        assert_rpc_error(&response, -32602, &id);
    }

    // Whitespace-only folder passes minLength but is rejected as business invalid_arguments.
    for name in ["project_open", "inspect_project", "export_timeline"] {
        let id = json!(next_id);
        next_id += 1;
        let arguments = if name == "export_timeline" {
            json!({"folder": "   ", "format": "srt"})
        } else {
            json!({"folder": "   "})
        };
        let (is_error, payload) = tool_call(&mut client, id, name, arguments);
        assert!(is_error, "{name} should reject whitespace folder");
        assert_eq!(payload["error"]["code"], "invalid_arguments");
    }

    // Version parsing boundaries: trim + case-insensitive prefixes + leading zeros.
    for (version, expected_id) in [
        ("  CURRENT  ", seeded.v2_id),
        ("V01", seeded.v1_id),
        (" version01 ", seeded.v1_id),
        ("REV1", seeded.v1_id),
        ("r01", seeded.v1_id),
        ("latest", seeded.v2_id),
    ] {
        let id = json!(next_id);
        next_id += 1;
        let (is_error, payload) = tool_call(
            &mut client,
            id,
            "export_timeline",
            json!({"folder": folder, "format": "srt", "version": version}),
        );
        assert!(!is_error, "version {version:?} should resolve: {payload}");
        assert_eq!(payload["version"]["id"], json!(expected_id), "version {version:?}");
    }
    let unknown_uuid = Uuid::new_v4().to_string();
    for version in ["   ", "v0", "vx", unknown_uuid.as_str()] {
        let id = json!(next_id);
        next_id += 1;
        let (is_error, payload) = tool_call(
            &mut client,
            id,
            "export_timeline",
            json!({"folder": folder, "format": "srt", "version": version}),
        );
        assert!(is_error, "version {version:?} should fail");
        assert_eq!(payload["error"]["code"], "revision_not_found");
    }

    assert_eq!(manifest_bytes(&data, seeded.project_id), bytes_before);
    assert_eq!(revision_dir_entries(&data, seeded.project_id), Vec::<String>::new());
    let finished = client.finish();
    // 8 null cases + 3 whitespace + 6 version successes + 4 version failures = 21
    finished.assert_clean_ok(21);
}
