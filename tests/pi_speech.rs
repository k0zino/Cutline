//! C08: embedded Pi speech tools reuse the same Cutline speech service as MCP.
//!
//! All media are synthetic FFmpeg fixtures and all transcription comes from an
//! offline faster-whisper substitute. These tests exercise a real `cutline`
//! HTTP server with a mock Pi RPC child; the real Pi binary/model turn is not
//! claimed by this file.

#![cfg(unix)]

use std::{
    fs,
    io::{BufRead as _, BufReader, Read as _, Write as _},
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use reqwest::Client;
use serde_json::{Value, json};

const PROCESS_TIMEOUT: Duration = Duration::from_secs(240);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);

fn cutline_binary() -> PathBuf {
    match std::env::var_os("CUTLINE_BIN") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from(env!("CARGO_BIN_EXE_cutline")),
    }
}

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).expect("write script");
    let mut permissions = fs::metadata(path).expect("metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).expect("chmod script");
}

fn run_ffmpeg(args: &[&str]) {
    let output = Command::new("ffmpeg")
        .args(args)
        .output()
        .expect("spawn ffmpeg");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}\nargs={args:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

const MOCK_PI_SCRIPT: &str = r#"#!/usr/bin/env python3
import json
import os
import sys
import threading
import time
from urllib.error import HTTPError
from urllib.request import Request, urlopen

state = {"provider": "mock-provider", "model": "mock-v1", "thinking": "high"}
lock = threading.Lock()
abort_event = threading.Event()
result_path = os.environ.get("C08_MOCK_RESULT")


def emit(obj):
    with lock:
        sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
        sys.stdout.flush()


def save_results(results):
    if not result_path:
        return
    with open(result_path, "w", encoding="utf-8") as handle:
        json.dump(results, handle, ensure_ascii=False)


def call_internal(tool, arguments, token=None):
    url = f"{os.environ['CUTLINE_URL']}/api/projects/{os.environ['CUTLINE_PROJECT_ID']}/internal/tool"
    req = Request(
        url,
        data=json.dumps({"tool": tool, "arguments": arguments}).encode(),
        headers={
            "Content-Type": "application/json",
            "X-Cutline-Client": "local",
            "X-Cutline-Internal-Token": token or os.environ["CUTLINE_INTERNAL_TOKEN"],
        },
        method="POST",
    )
    try:
        with urlopen(req, timeout=120) as resp:
            return resp.status, json.load(resp)
    except HTTPError as err:
        body = err.read().decode("utf-8", "replace")
        try:
            parsed = json.loads(body)
        except Exception:
            parsed = {"raw": body[:500]}
        return err.code, parsed


def run_ops(ops, results):
    emit({"type": "agent_start"})
    emit({"type": "turn_start"})
    for index, op in enumerate(ops):
        if not isinstance(op, dict):
            continue
        kind = op.get("op", "call")
        if kind == "save_token":
            with open(op["path"], "w", encoding="utf-8") as handle:
                handle.write(os.environ["CUTLINE_INTERNAL_TOKEN"])
            results.append({"op": "save_token", "ok": True})
            save_results(results)
            continue
        if kind in ("wait_abort", "wait_abort_hold"):
            call_id = f"wait-{index}"
            emit({"type": "tool_execution_start", "toolCallId": call_id, "toolName": "bash", "args": {"command": "sleep 30"}})
            deadline = time.monotonic() + 60
            aborted = False
            while time.monotonic() < deadline:
                if abort_event.is_set():
                    aborted = True
                    break
                time.sleep(0.02)
            if aborted and kind == "wait_abort_hold":
                marker = op.get("marker")
                if marker:
                    with open(marker, "w", encoding="utf-8") as handle:
                        handle.write("aborted")
                release = op.get("release")
                if release:
                    hold_deadline = time.monotonic() + 60
                    while time.monotonic() < hold_deadline and not os.path.exists(release):
                        time.sleep(0.02)
            if aborted:
                emit({
                    "type": "tool_execution_end",
                    "toolCallId": call_id,
                    "toolName": "bash",
                    "result": {"content": [{"type": "text", "text": "aborted"}], "details": {}},
                    "isError": True,
                    "durationMs": 50,
                })
                emit({"type": "agent_end", "messages": [], "willRetry": False})
                emit({"type": "agent_settled", "aborted": True})
                return True
            emit({"type": "agent_settled", "aborted": False})
            return False
        if kind == "sleep_until_file":
            deadline = time.monotonic() + 60
            while time.monotonic() < deadline and not os.path.exists(op["path"]):
                time.sleep(0.02)
            results.append({"op": "sleep_until_file", "seen": os.path.exists(op["path"])})
            save_results(results)
            continue
        if kind != "call":
            results.append({"op": kind, "error": "unsupported op"})
            save_results(results)
            continue
        tool = op["tool"]
        arguments = op.get("arguments") or {}
        call_id = f"call-{index}"
        emit({"type": "tool_execution_start", "toolCallId": call_id, "toolName": tool, "args": arguments})
        status, payload = call_internal(tool, arguments, op.get("token"))
        content = payload.get("content") if isinstance(payload, dict) else None
        block_types = [block.get("type") for block in content] if isinstance(content, list) else []
        results.append({
            "index": index,
            "tool": tool,
            "arguments": arguments,
            "status": status,
            "payload": payload,
            "block_types": block_types,
        })
        save_results(results)
        summary = payload.get("summary") if isinstance(payload, dict) else None
        if not summary and isinstance(payload, dict):
            summary = payload.get("error") or "error"
        text = json.dumps(payload, ensure_ascii=False)
        emit({
            "type": "tool_execution_end",
            "toolCallId": call_id,
            "toolName": tool,
            "result": {"content": [{"type": "text", "text": text}], "details": {"summary": summary or ""}},
            "isError": not (isinstance(payload, dict) and payload.get("ok")),
            "durationMs": 25,
        })
    emit({"type": "message_start", "message": {"role": "assistant", "content": []}})
    for delta in ("Pi 口播流程完成，", "已复用同一应用服务。"):
        emit({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "contentIndex": 0, "delta": delta}})
    emit({
        "type": "message_end",
        "message": {
            "role": "assistant",
            "content": [{"type": "text", "text": "Pi 口播流程完成，已复用同一应用服务。"}],
            "usage": {"input": 321, "output": 45, "cacheRead": 100, "cacheWrite": 0, "totalTokens": 466, "cost": {"total": 0.001}},
        },
    })
    emit({"type": "turn_end", "message": {"role": "assistant"}, "toolResults": []})
    emit({"type": "agent_end", "messages": [], "willRetry": False})
    emit({"type": "agent_settled", "aborted": False})
    return False


def run_prompt(message):
    abort_event.clear()
    marker = "C08_OPS:"
    if marker in message:
        raw = message.split(marker, 1)[1].strip()
        try:
            ops = json.loads(raw)
        except Exception as exc:
            ops = [{"op": "invalid", "error": str(exc)}]
        run_ops(ops, [])
        return
    if "C08_WAIT_ABORT" in message:
        run_ops([{"op": "wait_abort"}], [])
        return
    run_ops([], [])


for raw_line in sys.stdin.buffer:
    line = raw_line.rstrip(b"\r\n")
    if not line:
        continue
    cmd = json.loads(line.decode("utf-8"))
    cid = cmd.get("id")
    ctype = cmd.get("type")
    if ctype == "get_state":
        emit({"type": "extension_ui_request", "method": "setStatus", "statusKey": "cutline:approval", "statusText": "ready-v1"})
        emit({
            "id": cid,
            "type": "response",
            "command": "get_state",
            "success": True,
            "data": {
                "model": {"id": state["model"], "name": "Mock V1", "provider": state["provider"], "reasoning": True, "input": ["text"]},
                "thinkingLevel": state["thinking"],
                "isStreaming": False,
            },
        })
    elif ctype == "get_available_models":
        emit({
            "id": cid,
            "type": "response",
            "command": "get_available_models",
            "success": True,
            "data": {
                "models": [{
                    "id": "mock-v1",
                    "name": "Mock V1",
                    "provider": "mock-provider",
                    "reasoning": True,
                    "input": ["text"],
                    "thinkingLevelMap": {"off": None, "high": "high"},
                }]
            },
        })
    elif ctype == "set_model":
        state["provider"] = cmd["provider"]
        state["model"] = cmd["modelId"]
        emit({"id": cid, "type": "response", "command": "set_model", "success": True, "data": {}})
    elif ctype == "set_thinking_level":
        state["thinking"] = cmd["level"]
        emit({"id": cid, "type": "response", "command": "set_thinking_level", "success": True})
    elif ctype == "prompt":
        emit({"id": cid, "type": "response", "command": "prompt", "success": True, "data": {"disposition": "started"}})
        threading.Thread(target=run_prompt, args=(cmd["message"],), daemon=True).start()
    elif ctype in ("abort", "clear_queue"):
        abort_event.set()
        emit({"id": cid, "type": "response", "command": ctype, "success": True})
"#;

struct Fixture {
    _temp: tempfile::TempDir,
    source_mp4: PathBuf,
    whisper_json: PathBuf,
    whisper_py: PathBuf,
    model: PathBuf,
    mock_pi: PathBuf,
    result_path: PathBuf,
    token_path: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let source_mp4 = temp.path().join("source.mp4");
        let tone_expr = "0.5*sin(2*PI*440*t)*lt(mod(t\\,4.5)\\,2.5)";
        run_ffmpeg(&[
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=25:duration=12",
            "-f",
            "lavfi",
            "-i",
            &format!("aevalsrc={tone_expr}:s=48000:d=12"),
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
            source_mp4.to_str().expect("utf8 source"),
        ]);
        let whisper_json = temp.path().join("whisper.json");
        let sec = |frame: i64| frame as f64 / 25.0;
        let words = |items: &[(&str, i64, i64)]| -> Vec<Value> {
            items
                .iter()
                .map(|(text, start, end)| {
                    json!({
                        "word": text,
                        "start": sec(*start),
                        "end": sec(*end),
                    })
                })
                .collect()
        };
        let transcript = json!({
            "language": "zh",
            "segments": [
                {
                    "start": sec(5),
                    "end": sec(60),
                    "text": "我们今天 我们今天讲三个问题",
                    "words": words(&[
                        ("我们", 5, 15),
                        ("今天", 15, 25),
                        ("我们", 25, 35),
                        ("今天", 35, 45),
                        ("讲", 45, 50),
                        ("三个", 50, 55),
                        ("问题", 55, 60),
                    ]),
                },
                {
                    "start": sec(115),
                    "end": sec(165),
                    "text": "这个功能 这个功能好",
                    "words": words(&[
                        ("这个", 115, 125),
                        ("功能", 125, 135),
                        ("这个", 135, 145),
                        ("功能", 145, 155),
                        ("好", 155, 165),
                    ]),
                },
                {
                    "start": sec(230),
                    "end": sec(285),
                    "text": "结束语",
                    "words": words(&[("结束", 230, 255), ("语", 255, 285)]),
                },
            ]
        });
        fs::write(
            &whisper_json,
            serde_json::to_vec_pretty(&transcript).expect("json"),
        )
        .expect("write whisper json");
        let whisper_py = temp.path().join("fake-faster-whisper.py");
        write_executable(
            &whisper_py,
            r#"#!/usr/bin/env python3
import os, sys
if len(sys.argv) <= 3:
    print("9.9.9")
else:
    with open(os.environ["CUTLINE_FAKE_WHISPER_JSON"], "r", encoding="utf-8") as f:
        sys.stdout.write(f.read())
"#,
        );
        let model = temp.path().join("fake-model.bin");
        fs::write(&model, b"fake model bytes").expect("write model");
        let mock_pi = temp.path().join("mock_pi.py");
        write_executable(&mock_pi, MOCK_PI_SCRIPT);
        let result_path = temp.path().join("mock-result.json");
        let token_path = temp.path().join("saved-token.txt");
        Self {
            _temp: temp,
            source_mp4,
            whisper_json,
            whisper_py,
            model,
            mock_pi,
            result_path,
            token_path,
        }
    }

    fn whisper_envs(&self) -> Vec<(String, String)> {
        vec![
            ("CUTLINE_PYTHON".into(), self.whisper_py.to_string_lossy().into_owned()),
            (
                "CUTLINE_WHISPER_MODEL".into(),
                self.model.to_string_lossy().into_owned(),
            ),
            ("CUTLINE_WHISPER_MODEL_VERSION".into(), "fake-v1".into()),
            (
                "CUTLINE_FAKE_WHISPER_JSON".into(),
                self.whisper_json.to_string_lossy().into_owned(),
            ),
        ]
    }
}

struct Server {
    child: Child,
    origin: String,
    stderr: Option<thread::JoinHandle<String>>,
    stdout: Option<thread::JoinHandle<()>>,
}

impl Server {
    fn start(fixture: &Fixture, data: &Path, extra_env: &[(String, String)], clear_whisper: bool) -> Self {
        let mut command = Command::new(cutline_binary());
        for key in [
            "CUTLINE_URL",
            "CUTLINE_INTERNAL_TOKEN",
            "CUTLINE_PROJECT_ID",
            "CUTLINE_DATA",
            "CUTLINE_PORT",
            "CUTLINE_PI_BIN",
            "CUTLINE_WHISPER_CLI",
            "CUTLINE_WHISPER_BIN",
            "CUTLINE_PYTHON",
            "CUTLINE_WHISPER_MODEL",
            "CUTLINE_WHISPER_MODEL_VERSION",
            "CUTLINE_FAKE_WHISPER_JSON",
            "OPENAI_API_KEY",
            "CUTLINE_MODEL",
        ] {
            command.env_remove(key);
        }
        command
            .env("CUTLINE_PORT", "0")
            .env("CUTLINE_DATA", data)
            .env("CUTLINE_RUNTIME", "pi")
            .env("CUTLINE_PI", &fixture.mock_pi)
            .env("CUTLINE_RESPONSES_URL", "")
            .env("FILMCRAFT_CLI", "")
            .env("FFMPEG", "ffmpeg")
            .env("C08_MOCK_RESULT", &fixture.result_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null());
        if !clear_whisper {
            for (key, value) in fixture.whisper_envs() {
                command.env(key, value);
            }
        }
        for (key, value) in extra_env {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("spawn cutline server");
        let stdout = child.stdout.take().expect("stdout");
        let stderr = child.stderr.take().expect("stderr");
        let (line_tx, line_rx) = mpsc::channel();
        let _stdout_reader = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let text = line.trim_end().to_owned();
                        let _ = line_tx.send(text);
                    }
                }
            }
        });
        let first = line_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("server startup line");
        assert!(
            first.starts_with("Cutline: http://127.0.0.1:"),
            "unexpected startup line: {first:?}"
        );
        let origin = first.split_whitespace().last().expect("origin").to_owned();
        let stdout = thread::spawn(move || {
            while line_rx.recv_timeout(Duration::from_secs(1)).is_ok() {}
        });
        let stderr = thread::spawn(move || {
            let mut text = String::new();
            let mut reader = BufReader::new(stderr);
            let _ = reader.read_to_string(&mut text);
            text
        });
        Self {
            child,
            origin,
            stderr: Some(stderr),
            stdout: Some(stdout),
        }
    }

    fn stop(mut self) -> String {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Some(handle) = self.stdout.take() {
            let _ = handle.join();
        }
        self.stderr
            .take()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

async fn request_json(
    client: &Client,
    method: reqwest::Method,
    url: &str,
    body: Option<Value>,
    headers: &[(&str, &str)],
) -> (u16, Value) {
    let mut request = client.request(method, url);
    for (key, value) in headers {
        request = request.header(*key, *value);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.expect("http request");
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    let value = serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text}));
    (status, value)
}

async fn http_json(client: &Client, method: reqwest::Method, url: &str, body: Option<Value>) -> (u16, Value) {
    request_json(client, method, url, body, &[("X-Cutline-Client", "local")]).await
}

async fn create_project_with_video(client: &Client, origin: &str, name: &str, video: &Path) -> (String, Value) {
    let (status, project) = http_json(
        client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects"),
        Some(json!({"name": name})),
    )
    .await;
    assert_eq!(status, 201, "create project failed: {project}");
    let project_id = project["id"].as_str().expect("project id").to_owned();
    let boundary = format!("c08boundary{}", uuid::Uuid::new_v4().simple());
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file\"; filename=\"clip.mp4\"\r\nContent-Type: video/mp4\r\n\r\n",
    );
    body.extend_from_slice(&fs::read(video).expect("read video"));
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let response = client
        .post(format!("{origin}/api/projects/{project_id}/assets"))
        .header("X-Cutline-Client", "local")
        .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
        .body(body)
        .send()
        .await
        .expect("upload asset");
    let status = response.status().as_u16();
    let uploaded: Value = response.json().await.expect("upload json");
    assert_eq!(status, 200, "upload failed: {uploaded}");
    assert_eq!(uploaded["assets"][0]["frames"], json!(300));
    (project_id, uploaded)
}

async fn get_project(client: &Client, origin: &str, project_id: &str) -> Value {
    let (status, project) =
        http_json(client, reqwest::Method::GET, &format!("{origin}/api/projects/{project_id}"), None)
            .await;
    assert_eq!(status, 200, "get project failed: {project}");
    project
}

async fn wait_turn(client: &Client, origin: &str, project_id: &str) -> Value {
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        let project = get_project(client, origin, project_id).await;
        if let Some(turn) = project["turns"].as_array().and_then(|turns| turns.last()) {
            if turn["status"] != json!("running") {
                return project;
            }
        }
        assert!(Instant::now() < deadline, "timed out waiting for Pi turn");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_revision_count(client: &Client, origin: &str, project_id: &str, count: usize) -> Value {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let project = get_project(client, origin, project_id).await;
        let revisions_ready = project["revisions"].as_array().map_or(0, Vec::len) >= count;
        let turn_terminal = !project["turns"]
            .as_array()
            .and_then(|turns| turns.last())
            .is_some_and(|turn| turn["status"] == json!("running"));
        if revisions_ready && turn_terminal {
            return project;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {count} revisions and terminal manual turn");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn read_mock_results(fixture: &Fixture) -> Vec<Value> {
    let text = fs::read_to_string(&fixture.result_path).expect("read mock results");
    serde_json::from_str::<Vec<Value>>(&text).expect("parse mock results")
}

async fn internal_call(
    client: &Client,
    url: &str,
    token: &str,
    tool: &str,
    arguments: Value,
) -> (u16, Value) {
    request_json(
        client,
        reqwest::Method::POST,
        url,
        Some(json!({"tool": tool, "arguments": arguments})),
        &[
            ("X-Cutline-Client", "local"),
            ("X-Cutline-Internal-Token", token),
        ],
    )
    .await
}

async fn start_wait_turn_with_token(
    client: &Client,
    origin: &str,
    project_id: &str,
    fixture: &Fixture,
) -> (String, String) {
    let _ = fs::remove_file(&fixture.token_path);
    let ops = json!([
        {"op":"save_token","path":fixture.token_path.to_string_lossy()},
        {"op":"wait_abort"}
    ]);
    let message = format!("C08_OPS:{}", serde_json::to_string(&ops).unwrap());
    let (status, started) = http_json(
        client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects/{project_id}/turns"),
        Some(json!({"text": message})),
    )
    .await;
    assert_eq!(status, 202, "start wait turn failed: {started}");
    let turn_id = started["turns"]
        .as_array()
        .and_then(|turns| turns.last())
        .and_then(|turn| turn["id"].as_str())
        .expect("wait turn id")
        .to_owned();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let token_ready = fixture.token_path.is_file();
        let project = get_project(client, origin, project_id).await;
        let ready = project["turns"]
            .as_array()
            .and_then(|turns| turns.last())
            .is_some_and(|turn| {
                turn["id"].as_str() == Some(turn_id.as_str())
                    && turn["status"] == json!("running")
                    && turn["steps"]
                        .as_array()
                        .is_some_and(|steps| !steps.is_empty())
            });
        if token_ready && ready {
            break;
        }
        assert!(Instant::now() < deadline, "mock Pi wait turn did not become ready");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let token = fs::read_to_string(&fixture.token_path).expect("read saved token");
    (turn_id, token)
}

async fn stop_active_turn(
    client: &Client,
    origin: &str,
    project_id: &str,
    turn_id: &str,
) -> Value {
    let (status, stopped) = http_json(
        client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects/{project_id}/turns/{turn_id}/stop"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, 202, "stop turn failed: {stopped}");
    let project = wait_turn(client, origin, project_id).await;
    let turn = project["turns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|turn| turn["id"].as_str() == Some(turn_id))
        .expect("stopped turn");
    assert_eq!(turn["status"], json!("stopped"), "turn: {turn}");
    project
}

fn real_ffmpeg_path() -> String {
    let output = Command::new("sh")
        .arg("-c")
        .arg("command -v ffmpeg")
        .output()
        .expect("locate ffmpeg");
    let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    assert!(!path.is_empty(), "ffmpeg not found in PATH");
    path
}

async fn run_pi_turn(
    client: &Client,
    origin: &str,
    project_id: &str,
    fixture: &Fixture,
    ops: Value,
) -> (Value, Vec<Value>) {
    let _ = fs::remove_file(&fixture.result_path);
    let message = format!("C08_OPS:{}", serde_json::to_string(&ops).unwrap());
    let (status, started) = http_json(
        client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects/{project_id}/turns"),
        Some(json!({"text": message})),
    )
    .await;
    assert_eq!(status, 202, "start Pi turn failed: {started}");
    let project = wait_turn(client, origin, project_id).await;
    let turn = project["turns"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(turn["status"], json!("done"), "Pi turn failed: {turn}");
    assert_eq!(turn["reply"], "Pi 口播流程完成，已复用同一应用服务。");
    assert_eq!(turn["usage"]["total_tokens"], json!(466));
    assert_eq!(turn["usage"]["input_tokens"], json!(321));
    assert_eq!(turn["usage"]["output_tokens"], json!(45));
    assert_eq!(turn["usage"]["cache_read_tokens"], json!(100));
    let results = read_mock_results(fixture);
    (project, results)
}

fn call_result<'a>(results: &'a [Value], index: usize) -> &'a Value {
    results
        .iter()
        .find(|entry| entry["index"].as_u64() == Some(index as u64))
        .unwrap_or_else(|| panic!("missing call index {index}: {results:?}"))
}

fn call_ok(results: &[Value], index: usize) -> Value {
    let entry = call_result(results, index);
    assert_eq!(entry["status"], json!(200), "call {index}: {entry}");
    assert_eq!(entry["payload"]["ok"], json!(true), "call {index}: {entry}");
    entry["payload"].clone()
}

fn call_err(results: &[Value], index: usize) -> (String, Value) {
    let entry = call_result(results, index);
    assert_eq!(entry["status"], json!(200), "call {index}: {entry}");
    assert_eq!(entry["payload"]["ok"], json!(false), "call {index}: {entry}");
    (
        entry["payload"]["code"].as_str().unwrap_or("").to_owned(),
        entry["payload"]["details"].clone(),
    )
}

fn content_text(payload: &Value) -> Value {
    let text = payload["content"][0]["text"].as_str().expect("text content");
    serde_json::from_str(text).unwrap_or_else(|_| json!(text))
}

fn assert_text_only(entry: &Value) {
    let types = entry["block_types"].as_array().expect("block types");
    assert!(!types.is_empty(), "missing content blocks: {entry}");
    for block in types {
        assert_eq!(block, &json!("text"), "speech response must be text-only: {entry}");
    }
}

fn manifest_revision_geometry(revision: &Value) -> Value {
    let clips: Vec<Value> = revision["clips"]
        .as_array()
        .unwrap()
        .iter()
        .map(|clip| {
            json!({
                "in_frame": clip["in_frame"],
                "out_frame": clip["out_frame"],
                "start_frame": clip["start_frame"],
                "speed": clip["speed"],
                "gain_db": clip["gain_db"],
                "scale": clip["scale"],
                "focus_x": clip["focus_x"],
                "focus_y": clip["focus_y"],
            })
        })
        .collect();
    let captions: Vec<Value> = revision["captions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|caption| {
            json!({
                "start_frame": caption["start_frame"],
                "end_frame": caption["end_frame"],
                "text": caption["text"],
                "style": caption["style"],
                "position": caption["position"],
            })
        })
        .collect();
    json!({
        "number": revision["number"],
        "frames": revision["frames"],
        "width": revision["width"],
        "height": revision["height"],
        "rate": revision["rate"],
        "clips": clips,
        "captions": captions,
        "mix": revision["mix"],
        "overlays": revision["overlays"],
    })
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
    fn spawn(data: &Path, fixture: &Fixture) -> Self {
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
            "CUTLINE_WHISPER_CLI",
            "CUTLINE_WHISPER_BIN",
            "CUTLINE_PYTHON",
            "CUTLINE_WHISPER_MODEL",
            "CUTLINE_WHISPER_MODEL_VERSION",
            "CUTLINE_FAKE_WHISPER_JSON",
        ] {
            command.env_remove(key);
        }
        for (key, value) in fixture.whisper_envs() {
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
        let mut child = command.spawn().expect("spawn cutline mcp serve");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let stderr = child.stderr.take().expect("stderr");
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(line.trim_end_matches(['\n', '\r']).to_owned()).is_err() {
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
        let mut client = Self {
            child,
            stdin: Some(stdin),
            lines,
            stderr_thread: Some(stderr_thread),
            next_id: 1,
            deadline: Instant::now() + PROCESS_TIMEOUT,
        };
        client.initialize();
        client
    }

    fn write_value(&mut self, value: &Value) {
        let text = serde_json::to_string(value).expect("serialize");
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{text}").and_then(|_| stdin.flush()).expect("write stdin");
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        assert!(Instant::now() < self.deadline, "MCP deadline exceeded");
        let id = self.next_id;
        self.next_id += 1;
        self.write_value(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        let wait = self
            .deadline
            .saturating_duration_since(Instant::now())
            .min(REQUEST_TIMEOUT);
        let line = self.lines.recv_timeout(wait).expect("wait MCP response");
        let value: Value = serde_json::from_str(&line).expect("MCP JSON");
        assert_eq!(value["id"], json!(id), "response id mismatch: {value}");
        value
    }

    fn initialize(&mut self) {
        let response = self.rpc(
            "initialize",
            json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"c08-flow","version":"0"}}),
        );
        assert!(response.get("error").is_none(), "initialize failed: {response}");
        self.write_value(&json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}));
    }

    fn tool_ok(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.rpc("tools/call", json!({"name": name, "arguments": arguments}));
        assert!(response.get("error").is_none(), "RPC error: {response}");
        let result = &response["result"];
        assert_eq!(result["isError"], json!(false), "tool failed: {response}");
        let text = result["content"][0]["text"].as_str().expect("text");
        serde_json::from_str(text).unwrap_or_else(|error| panic!("tool text JSON: {error}: {text}"))
    }

    fn project_task_ok(&mut self, folder: &str, action: &str, input: Option<Value>) -> Value {
        let mut arguments = json!({"folder": folder, "action": action});
        if let Some(input) = input {
            arguments["input"] = input;
        }
        self.tool_ok("project_task", arguments)
    }

    fn close(mut self) -> (ExitStatus, String) {
        drop(self.stdin.take());
        let started = Instant::now();
        let status = loop {
            match self.child.try_wait().expect("try_wait") {
                Some(status) => break status,
                None if started.elapsed() >= Duration::from_secs(30) => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    panic!("MCP did not exit after EOF");
                }
                None => thread::sleep(Duration::from_millis(10)),
            }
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extension_keeps_four_core_tools_and_speech_shapes() {
    let source = include_str!("../extensions/cutline.ts");
    let registrations: Vec<&str> = source
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let rest = line.strip_prefix("name: \"")?;
            let name = rest.split('"').next()?;
            Some(name)
        })
        .filter(|name| {
            matches!(
                *name,
                "inspect_project" | "view_frames" | "transcribe_audio" | "apply_edit"
            )
        })
        .collect();
    assert_eq!(
        registrations,
        vec!["inspect_project", "view_frames", "transcribe_audio", "apply_edit"],
        "Pi must keep exactly four core tools"
    );
    assert_eq!(source.matches("pi.registerTool({").count(), 4, "no fifth Pi tool allowed");
    assert!(source.contains("speechQuerySchema"));
    assert!(source.contains("speechMutationSchema"));
    assert!(source.contains("cutline.speech.v1"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_speech_matches_mcp_geometry_and_preserves_manual_caption_and_lock() {
    let fixture = Fixture::new();
    let client = Client::new();
    let data = fixture._temp.path().join("pi-data");
    let server = Server::start(&fixture, &data, &[], false);
    let origin = server.origin.clone();
    let (project_id, _) = create_project_with_video(&client, &origin, "C08 Pi/MCP 几何", &fixture.source_mp4).await;

    // Turn 1: transcribe source, create v1 with caption, and build the speech index.
    let (_, results1) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([
            {"op":"call","tool":"transcribe_audio","arguments":{"target":"source","id":"a1","language":"zh","compact":false}},
            {"op":"call","tool":"apply_edit","arguments":{
                "expected_revision": null,
                "operations":[{"op":"append","asset_id":"a1","in_frame":0,"out_frame":300}],
                "caption_ops":[{"op":"add","start_frame":120,"end_frame":150,"text":"开场字幕"}],
                "proof":"none",
                "compact":false
            }},
            {"op":"call","tool":"apply_edit","arguments":{"speech":{"action":"speech_index_build","input":{
                "expected_revision":"v1","snapshot_id":"idx-v1","language":"zh","compact":false
            }}}},
            {"op":"call","tool":"inspect_project","arguments":{"speech":{"action":"speech_index","input":{
                "index_snapshot":"idx-v1","limit":20,"compact":false
            }}}}
        ]),
    )
    .await;
    call_ok(&results1, 0);
    call_ok(&results1, 1);
    call_ok(&results1, 2);
    let index_v1 = call_ok(&results1, 3);
    let index_data: Value = content_text(&index_v1);
    let sentence = &index_data["sentences"][0];
    let clip_id = sentence["clip_id"].as_str().unwrap().to_string();
    let w1 = sentence["words"][0]["word_id"].as_str().unwrap().to_string();
    let w2 = sentence["words"][1]["word_id"].as_str().unwrap().to_string();
    assert_eq!(sentence["body_text"], json!("我们今天 我们今天讲三个问题"));
    assert!(index_data["freshness"]["fresh"] == json!(true));

    let manifest_path = data.join("projects").join(&project_id).join("project.json");
    let v1_before = fs::read(&manifest_path).expect("manifest v1");
    // Turn 2: strict speech remove_words (same request as MCP below) + duplicate callback replay.
    let strict_edit = json!({
        "schema":"cutline.speech.v1",
        "project_id":project_id,
        "expected_revision":"v1",
        "index_snapshot":"idx-v1",
        "request_id":"c08-same-geometry-req",
        "edits":[{"op":"remove_words","clip":clip_id,"first":w1,"last_inclusive":w2}],
        "proof":"none",
        "compact":false
    });
    let (project_after_v2, results2) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([
            {"op":"call","tool":"apply_edit","arguments":strict_edit},
            {"op":"call","tool":"apply_edit","arguments":strict_edit}
        ]),
    )
    .await;
    let first = call_ok(&results2, 0);
    let replay = call_ok(&results2, 1);
    assert_text_only(call_result(&results2, 0));
    assert_text_only(call_result(&results2, 1));
    let first_json = content_text(&first);
    let replay_json = content_text(&replay);
    assert_eq!(first_json["kind"], json!("speech_edit"));
    assert_eq!(first_json["frames"], json!(280));
    assert_eq!(first_json["replayed"], json!(false));
    assert_eq!(first_json["commit"]["replayed"], json!(false));
    assert_eq!(first_json["commit"]["preview_state"], json!("playable"));
    assert_eq!(replay_json["replayed"], json!(true));
    assert_eq!(replay_json["commit"]["replayed"], json!(true));
    assert_eq!(first_json["commit"]["revision_id"], replay_json["commit"]["revision_id"]);
    assert_eq!(replay_json["version_count"], json!(2));
    assert_eq!(project_after_v2["revisions"].as_array().unwrap().len(), 2);
    assert_ne!(fs::read(&manifest_path).unwrap(), v1_before);
    let pi_v2 = project_after_v2["revisions"][1].clone();
    assert_eq!(pi_v2["parent"], project_after_v2["revisions"][0]["id"]);
    assert_eq!(pi_v2["frames"], json!(280));
    assert_eq!(pi_v2["clips"].as_array().unwrap().len(), 2);
    assert_eq!(pi_v2["clips"][0]["in_frame"], json!(0));
    assert_eq!(pi_v2["clips"][0]["out_frame"], json!(5));
    assert_eq!(pi_v2["clips"][1]["in_frame"], json!(25));
    assert_eq!(pi_v2["clips"][1]["out_frame"], json!(300));
    assert_eq!(pi_v2["captions"][0]["start_frame"], json!(100));
    assert_eq!(pi_v2["captions"][0]["end_frame"], json!(130));

    // MCP entry: same media, same request_id, same speech request.
    let mcp_data = fixture._temp.path().join("mcp-data");
    let mcp_ws = fixture._temp.path().join("mcp-ws");
    fs::create_dir_all(&mcp_ws).unwrap();
    let mut mcp = McpClient::spawn(&mcp_data, &fixture);
    let folder = mcp_ws.canonicalize().unwrap().to_str().unwrap().to_string();
    let opened = mcp.project_task_ok(&folder, "open", None);
    let mcp_project_id = opened["project"]["id"].as_str().unwrap().to_string();
    fs::copy(&fixture.source_mp4, mcp_ws.join("clip.mp4")).unwrap();
    let imported = mcp.project_task_ok(
        &folder,
        "import",
        Some(json!({"kind":"video","path":"clip.mp4","compact":false})),
    );
    assert_eq!(imported["result"]["asset"]["frames"], json!(300));
    mcp.project_task_ok(
        &folder,
        "transcribe",
        Some(json!({"target":"source","id":"a1","language":"zh","compact":false})),
    );
    mcp.project_task_ok(
        &folder,
        "apply_edit",
        Some(json!({
            "project_id": mcp_project_id,
            "request_id": "mcp-v1",
            "expected_revision": null,
            "operations":[{"op":"append","asset_id":"a1","in_frame":0,"out_frame":300}],
            "caption_ops":[{"op":"add","start_frame":120,"end_frame":150,"text":"开场字幕"}],
            "proof":"none",
            "compact":false
        })),
    );
    mcp.project_task_ok(
        &folder,
        "speech_index_build",
        Some(json!({
            "project_id": mcp_project_id,
            "expected_revision":"v1",
            "snapshot_id":"idx-v1",
            "language":"zh",
            "compact":false
        })),
    );
    let mcp_index = mcp.project_task_ok(
        &folder,
        "speech_index",
        Some(json!({"index_snapshot":"idx-v1","limit":20,"compact":false})),
    );
    assert_eq!(mcp_index["result"]["sentences"][0]["body_text"], json!("我们今天 我们今天讲三个问题"));
    let mcp_clip = mcp_index["result"]["sentences"][0]["clip_id"].as_str().unwrap().to_string();
    let mcp_w1 = mcp_index["result"]["sentences"][0]["words"][0]["word_id"].as_str().unwrap().to_string();
    let mcp_w2 = mcp_index["result"]["sentences"][0]["words"][1]["word_id"].as_str().unwrap().to_string();
    let mcp_edit = mcp.project_task_ok(
        &folder,
        "apply_edit",
        Some(json!({
            "schema":"cutline.speech.v1",
            "project_id": mcp_project_id,
            "expected_revision":"v1",
            "index_snapshot":"idx-v1",
            "request_id":"c08-same-geometry-req",
            "edits":[{"op":"remove_words","clip":mcp_clip,"first":mcp_w1,"last_inclusive":mcp_w2}],
            "proof":"none",
            "compact":false
        })),
    );
    assert_eq!(mcp_edit["commit"]["revision_number"], json!(2));
    let (status, stderr) = mcp.close();
    assert!(status.success(), "MCP exit failed: {stderr}");
    let mcp_manifest: Value = serde_json::from_slice(
        &fs::read(mcp_data.join("projects").join(&mcp_project_id).join("project.json")).unwrap(),
    )
    .unwrap();
    let mcp_v2 = mcp_manifest["revisions"][1].clone();
    assert_eq!(
        manifest_revision_geometry(&pi_v2),
        manifest_revision_geometry(&mcp_v2),
        "Pi and MCP must yield identical geometry for the same media/request"
    );

    // Manual caption edit via desktop HTTP API advances to v3; then Pi must
    // preserve it and reject a locked word with zero writes.
    let v2_id = pi_v2["id"].as_str().unwrap().to_string();
    let mut edited_captions = pi_v2["captions"].as_array().unwrap().clone();
    edited_captions[0]["text"] = json!("人工改字保留");
    let (status, edit_body) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects/{project_id}/edits"),
        Some(json!({
            "expected_revision": v2_id,
            "action": "captions",
            "captions": edited_captions,
        })),
    )
    .await;
    assert_eq!(status, 202, "manual caption edit failed: {edit_body}");
    let project_v3 = wait_revision_count(&client, &origin, &project_id, 3).await;
    let v3 = project_v3["revisions"][2].clone();
    let v3_id = v3["id"].as_str().unwrap().to_string();
    assert_eq!(v3["captions"][0]["text"], json!("人工改字保留"));

    let (_, results3) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([
            {"op":"call","tool":"apply_edit","arguments":{"speech":{"action":"speech_index_build","input":{
                "expected_revision":"v3","snapshot_id":"idx-v3","language":"zh","compact":false
            }}}},
            {"op":"call","tool":"inspect_project","arguments":{"speech":{"action":"speech_index","input":{
                "index_snapshot":"idx-v3","limit":20,"compact":false
            }}}}
        ]),
    )
    .await;
    call_ok(&results3, 0);
    let idx_v3 = content_text(&call_ok(&results3, 1));
    let third = idx_v3["sentences"]
        .as_array()
        .unwrap()
        .iter()
        .find(|sentence| sentence["body_text"] == json!("结束语"))
        .expect("third sentence");
    let third_clip = third["clip_id"].as_str().unwrap().to_string();
    let first_third = &third["words"][0];
    let second_third = &third["words"][1];
    let lock_word = first_third["word_id"].as_str().unwrap().to_string();
    let lock_start = first_third["timeline_range"]["start_frame"].as_i64().unwrap();
    let lock_end = first_third["timeline_range"]["end_frame"].as_i64().unwrap();

    let (status, lock_body) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects/{project_id}/protections/locks"),
        Some(json!({
            "project_id": project_id,
            "expected_revision": v3_id,
            "request_id": "c08-lock-1",
            "object": {"kind":"timeline_range","start_frame":lock_start,"end_frame":lock_end}
        })),
    )
    .await;
    assert_eq!(status, 201, "lock failed: {lock_body}");
    let protection_path = data.join("projects").join(&project_id).join("protections.json");
    let protection_before = fs::read(&protection_path).expect("protections.json");
    let manifest_before_locked_edit: Value =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    let commits_path = data.join("projects").join(&project_id).join("commits.json");
    let commits_before_locked_edit = fs::read(&commits_path).ok();

    let (_, results4) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([
            {"op":"call","tool":"apply_edit","arguments":{
                "schema":"cutline.speech.v1",
                "project_id":project_id,
                "expected_revision":"v3",
                "index_snapshot":"idx-v3",
                "request_id":"c08-locked-edit",
                "edits":[{"op":"remove_words","clip":third_clip,"first":lock_word,"last_inclusive":lock_word}],
                "proof":"none","compact":false
            }}
        ]),
    )
    .await;
    let (locked_code, locked_details) = call_err(&results4, 0);
    assert_eq!(locked_code, "locked_region", "details={locked_details}");
    assert_eq!(locked_details["speech_code"], json!("locked_region"));
    assert_eq!(fs::read(&protection_path).unwrap(), protection_before);
    assert_eq!(fs::read(&commits_path).ok(), commits_before_locked_edit);
    let manifest_after_locked_edit: Value =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    assert_eq!(
        manifest_after_locked_edit["revisions"].as_array().unwrap()[..3],
        manifest_before_locked_edit["revisions"].as_array().unwrap()[..3],
        "locked rejection must not alter committed revisions"
    );
    assert_eq!(manifest_after_locked_edit["current"], manifest_before_locked_edit["current"]);
    let (_, results5) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([
            {"op":"call","tool":"apply_edit","arguments":{
                "schema":"cutline.speech.v1",
                "project_id":project_id,
                "expected_revision":"v3",
                "index_snapshot":"idx-v3",
                "request_id":"c08-manual-preserve",
                "edits":[{"op":"remove_words","clip":third_clip,
                    "first":second_third["word_id"].as_str().unwrap(),
                    "last_inclusive":second_third["word_id"].as_str().unwrap()}],
                "proof":"none","compact":false
            }}
        ]),
    )
    .await;
    let preserved = content_text(&call_ok(&results5, 0));
    assert_eq!(preserved["frames"], json!(250));
    assert_eq!(preserved["revision_number"], json!(4));
    let project_v4 = get_project(&client, &origin, &project_id).await;
    let v4 = project_v4["revisions"][3].clone();
    assert_eq!(v4["captions"][0]["text"], json!("人工改字保留"));
    assert_eq!(v4["captions"][0]["start_frame"], json!(100));
    assert_eq!(v4["captions"][0]["end_frame"], json!(130));
    assert!(fs::read(&protection_path).is_ok(), "lock state must remain persisted");

    // Turn records, steps, usage, and legacy turn revision association stay intact.
    let turns = project_v4["turns"].as_array().unwrap();
    assert!(turns.len() >= 4);
    let legacy_turn = &turns[0];
    assert_eq!(legacy_turn["revision"], json!(project_v4["revisions"][0]["id"]));
    assert_eq!(legacy_turn["status"], json!("done"));
    assert!(legacy_turn["steps"].as_array().unwrap().len() >= 4);
    assert_eq!(legacy_turn["usage"]["total_tokens"], json!(466));
    let stderr = server.stop();
    assert!(!stderr.contains("panic"), "server stderr panic: {stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_speech_natural_pause_restore_review_and_audition_are_text_only() {
    let fixture = Fixture::new();
    let client = Client::new();
    let data = fixture._temp.path().join("data");
    let server = Server::start(&fixture, &data, &[], false);
    let origin = server.origin.clone();
    let (project_id, _) = create_project_with_video(&client, &origin, "C08 Pi 口播审片", &fixture.source_mp4).await;
    let (_, results1) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([
            {"op":"call","tool":"transcribe_audio","arguments":{"target":"source","id":"a1","language":"zh","compact":false}},
            {"op":"call","tool":"apply_edit","arguments":{
                "expected_revision":null,
                "operations":[{"op":"append","asset_id":"a1","in_frame":0,"out_frame":300}],
                "proof":"none","compact":false
            }},
            {"op":"call","tool":"apply_edit","arguments":{"speech":{"action":"speech_index_build","input":{
                "expected_revision":"v1","snapshot_id":"idx-p1","compact":false
            }}}},
            {"op":"call","tool":"apply_edit","arguments":{"speech":{"action":"speech_analyze","input":{
                "expected_revision":"v1","index_snapshot":"idx-p1","compact":false
            }}}}
        ]),
    )
    .await;
    call_ok(&results1, 0);
    call_ok(&results1, 1);
    let built_v1 = content_text(&call_ok(&results1, 2));
    assert_eq!(built_v1["snapshot_id"], json!("idx-p1"));
    let analysis = content_text(&call_ok(&results1, 3));
    let pause_candidates = analysis["adopted_pause_candidates"].as_array().unwrap();
    assert!(!pause_candidates.is_empty(), "expected automatic pause candidate: {analysis}");
    let candidate_id = pause_candidates[0]["candidate_id"].as_str().unwrap().to_string();
    let removed = pause_candidates[0]["removed_source_range"].as_object().unwrap();
    let removed_delta = removed["end_frame"].as_i64().unwrap() - removed["start_frame"].as_i64().unwrap();
    assert!(removed_delta > 0);

    let (_, results2) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([
            {"op":"call","tool":"apply_edit","arguments":{"speech":{"action":"apply_pause_candidate","input":{
                "project_id":project_id,"expected_revision":"v1","index_snapshot":"idx-p1",
                "request_id":"c08-pause-1","candidate_id":candidate_id
            }}}},
            {"op":"call","tool":"inspect_project","arguments":{"speech":{"action":"speech_candidates","input":{
                "index_snapshot":"idx-p1","kind":"pause","limit":20,"compact":false
            }}}},
            {"op":"call","tool":"apply_edit","arguments":{"speech":{"action":"speech_index_build","input":{
                "expected_revision":"v2","snapshot_id":"idx-p2","compact":false
            }}}},
            {"op":"call","tool":"inspect_project","arguments":{"speech":{"action":"speech_index","input":{
                "index_snapshot":"idx-p2","limit":20,"compact":false
            }}}},
            {"op":"call","tool":"apply_edit","arguments":{"compact":true,"speech":{"action":"apply_pause_candidate","input":{
                "project_id":project_id,"expected_revision":"v1","index_snapshot":"idx-p1",
                "request_id":"c08-pause-1","candidate_id":candidate_id
            }}}}
        ]),
    )
    .await;
    let pause_applied = content_text(&call_ok(&results2, 0));
    assert_eq!(pause_applied["kind"], json!("pause_trim"));
    assert_eq!(pause_applied["revision_number"], json!(2));
    assert_eq!(pause_applied["frames"], json!(300 - removed_delta));
    assert_eq!(pause_applied["commit"]["preview_state"], json!("playable"));
    assert_text_only(call_result(&results2, 0));
    let candidates = content_text(&call_ok(&results2, 1));
    assert!(candidates["items"].as_array().unwrap().iter().any(|item| {
        item["candidate"]["candidate_id"].as_str() == Some(candidate_id.as_str())
    }));
    let idx_p2 = content_text(&call_ok(&results2, 3));
    let compact_pause = call_ok(&results2, 4);
    assert_text_only(call_result(&results2, 4));
    let compact_pause_text = compact_pause["content"][0]["text"].as_str().expect("compact pause text");
    assert!(compact_pause_text.contains("pause_trim v2"), "outer compact must format pause result: {compact_pause_text}");
    assert!(compact_pause_text.contains("replayed=true"), "outer compact replay flag: {compact_pause_text}");
    let joins = idx_p2["joins"].as_array().unwrap();
    let restore_join = joins
        .iter()
        .find(|join| join["breath_available"] == json!(true))
        .expect("a breath-available join after pause trim");
    let join_id = restore_join["id"].as_str().unwrap().to_string();
    assert!(!joins.is_empty());

    let (_, results3) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([
            {"op":"call","tool":"apply_edit","arguments":{
                "schema":"cutline.speech.v1",
                "project_id":project_id,
                "expected_revision":"v2",
                "index_snapshot":"idx-p2",
                "request_id":"c08-restore-1",
                "edits":[{"op":"restore_pause","join":join_id,"amount":"one_breath"}],
                "proof":"none","compact":false
            }},
            {"op":"call","tool":"inspect_project","arguments":{"speech":{"action":"speech_review","input":{
                "version":"v3","limit":3,"compact":false
            }}}},
            {"op":"call","tool":"apply_edit","arguments":{"speech":{"action":"speech_preview_retry","input":{
                "version":"v3","compact":false
            }}}}
        ]),
    )
    .await;
    let restored = content_text(&call_ok(&results3, 0));
    assert_eq!(restored["frames"], json!(300));
    assert_eq!(restored["revision_number"], json!(3));
    assert_eq!(restored["commit"]["preview_state"], json!("playable"));
    assert_text_only(call_result(&results3, 0));
    let review = content_text(&call_ok(&results3, 1));
    assert_eq!(review["manual_judgment"]["confirmed_by_human"], json!(false));
    assert_eq!(review["manual_judgment"]["auto_approved"], json!(false));
    assert!(review["content_fingerprint"].as_str().is_some());
    assert_text_only(call_result(&results3, 1));
    let seam_id = review["automatic_detection"]["ordered_seam_ids"]
        .as_array()
        .and_then(|seams| seams.first())
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let preview_retry = content_text(&call_ok(&results3, 2));
    assert_eq!(preview_retry["new_version"], json!(false));
    assert_text_only(call_result(&results3, 2));

    // Audition only when a seam exists on the restored version review.
    if !seam_id.is_empty() {
        let (_, results4) = run_pi_turn(
            &client,
            &origin,
            &project_id,
            &fixture,
            json!([
                {"op":"call","tool":"inspect_project","arguments":{"speech":{"action":"speech_audition","input":{
                    "version":"v3","seam_id":seam_id,"context_ms":1000,"side":"a","compact":false
                }}}},
                {"op":"call","tool":"inspect_project","arguments":{"speech":{"action":"speech_review","input":{
                    "version":"v3","limit":3,"compact":true
                }}}}
            ]),
        )
        .await;
        let audition_payload = call_ok(&results4, 0);
        assert_text_only(call_result(&results4, 0));
        let audition = content_text(&audition_payload);
        let refs = audition["audio_references"].as_array().expect("audio references");
        assert_eq!(refs.len(), 2);
        let workspace_dir = data.join("projects").join(&project_id);
        for side in refs {
            let rel = side["workspace_relative_audio"].as_str().expect("relative audio");
            assert!(workspace_dir.join(rel).is_file(), "missing audition file {rel}");
            assert!(!rel.starts_with('/'), "relative audio leaked absolute path: {rel}");
        }
        assert!(!audition_payload.to_string().contains(&workspace_dir.to_string_lossy().to_string()));
        let compact_review = call_ok(&results4, 1);
        assert_text_only(call_result(&results4, 1));
        assert!(content_text(&compact_review).as_str().unwrap().contains("confirmed_by_human=false"));
    }
    let project = get_project(&client, &origin, &project_id).await;
    assert_eq!(project["revisions"].as_array().unwrap().len(), 3);
    let stderr = server.stop();
    assert!(!stderr.contains("panic"), "server stderr panic: {stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_auth_rejects_wrong_and_old_tokens_and_turn_exit_releases_writer() {
    let fixture = Fixture::new();
    let client = Client::new();
    let data = fixture._temp.path().join("data");
    let server = Server::start(&fixture, &data, &[], false);
    let origin = server.origin.clone();
    let (status, created) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects"),
        Some(json!({"name": "C08 鉴权与回合"})),
    )
    .await;
    assert_eq!(status, 201, "create project failed: {created}");
    let project_id = created["id"].as_str().unwrap().to_string();
    let project_url = format!("{origin}/api/projects/{project_id}");
    let internal_url = format!("{origin}/api/projects/{project_id}/internal/tool");

    let token_path = fixture.token_path.clone();
    let _ = fs::remove_file(&token_path);
    let wait_prompt = format!(
        "C08_OPS:{}",
        json!([
            {"op":"save_token","path": token_path.to_string_lossy()},
            {"op":"wait_abort"}
        ])
    );
    let (status, started) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{project_url}/turns"),
        Some(json!({"text": wait_prompt})),
    )
    .await;
    assert_eq!(status, 202, "start wait turn failed: {started}");
    let turn_id = started["turns"][0]["id"].as_str().unwrap().to_string();
    // Save token through the mock Pi child (test-only file), then verify auth.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !fs::exists(&token_path).unwrap_or(false) {
        assert!(Instant::now() < deadline, "mock Pi did not save token marker");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    // Wait until the mock Pi has started its wait tool (observable turn step).
    loop {
        let project = get_project(&client, &origin, &project_id).await;
        if project["turns"][0]["steps"].as_array().is_some_and(|steps| !steps.is_empty()) {
            break;
        }
        assert!(Instant::now() < deadline, "mock Pi wait step never appeared");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let old_token = fs::read_to_string(&token_path).unwrap();
    let inspect_body = json!({"tool":"inspect_project","arguments":{"compact":true}});
    let (status, body) = request_json(
        &client,
        reqwest::Method::POST,
        &internal_url,
        Some(inspect_body.clone()),
        &[("X-Cutline-Client", "local"), ("X-Cutline-Internal-Token", "forged-token")],
    )
    .await;
    assert_eq!(status, 403, "forged token must be rejected: {body}");
    assert!(!body.to_string().contains("forged-token"));
    let (status, body) = request_json(
        &client,
        reqwest::Method::POST,
        &internal_url,
        Some(inspect_body.clone()),
        &[("X-Cutline-Client", "local")],
    )
    .await;
    assert_eq!(status, 403, "missing token must be rejected: {body}");
    let (status, body) = request_json(
        &client,
        reqwest::Method::POST,
        &internal_url,
        Some(inspect_body.clone()),
        &[("X-Cutline-Client", "local"), ("X-Cutline-Internal-Token", old_token.as_str())],
    )
    .await;
    assert_eq!(status, 200, "active turn token must work: {body}");
    assert_eq!(body["ok"], json!(true));
    // A second turn while the first is active stays rejected.
    let (status, second_turn) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{project_url}/turns"),
        Some(json!({"text": "should be rejected"})),
    )
    .await;
    assert_eq!(status, 409, "second running turn must be rejected: {second_turn}");
    // Stop the running turn and wait for it to leave.
    let (status, stopped) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{project_url}/turns/{turn_id}/stop"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, 202, "stop turn failed: {stopped}");
    let project = wait_turn(&client, &origin, &project_id).await;
    assert_eq!(project["turns"][0]["status"], json!("stopped"));
    let (status, body) = request_json(
        &client,
        reqwest::Method::POST,
        &internal_url,
        Some(inspect_body.clone()),
        &[("X-Cutline-Client", "local"), ("X-Cutline-Internal-Token", old_token.as_str())],
    )
    .await;
    assert_eq!(status, 403, "old turn token must be rejected after completion: {body}");
    assert_eq!(project["revisions"].as_array().unwrap().len(), 0);

    // Documented workspace-session token contract: the token is stable for the
    // Workspace session (internal_tool_auth relies on this). It is 403 with no
    // active turn, but becomes usable again during a later active Pi turn.
    let (second_turn_id, second_token) = start_wait_turn_with_token(&client, &origin, &project_id, &fixture).await;
    assert_eq!(second_token, old_token, "workspace session token stays stable across turns");
    let (status, body) = request_json(
        &client,
        reqwest::Method::POST,
        &internal_url,
        Some(inspect_body.clone()),
        &[("X-Cutline-Client", "local"), ("X-Cutline-Internal-Token", old_token.as_str())],
    )
    .await;
    assert_eq!(status, 200, "workspace session token is authorized again on a later active turn: {body}");
    assert_eq!(body["ok"], json!(true));
    let stopped_project = stop_active_turn(&client, &origin, &project_id, &second_turn_id).await;
    assert_eq!(stopped_project["revisions"].as_array().unwrap().len(), 0);
    let (status, body) = request_json(
        &client,
        reqwest::Method::POST,
        &internal_url,
        Some(inspect_body.clone()),
        &[("X-Cutline-Client", "local"), ("X-Cutline-Internal-Token", old_token.as_str())],
    )
    .await;
    assert_eq!(status, 403, "token is rejected again after the later turn stops: {body}");

    // A fresh turn still starts and finishes: abort/exit released the writer.
    let (after, results) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([{"op":"call","tool":"inspect_project","arguments":{"compact":true}}]),
    )
    .await;
    assert_eq!(results.len(), 1);
    assert_eq!(after["turns"].as_array().unwrap().len(), 3);
    assert_eq!(after["turns"][2]["status"], json!("done"));
    let stderr = server.stop();
    assert!(!stderr.contains("panic"), "server stderr panic: {stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_speech_reopen_replays_same_commit_and_does_not_leak_writer() {
    let fixture = Fixture::new();
    let client = Client::new();
    let data = fixture._temp.path().join("data");
    let server = Server::start(&fixture, &data, &[], false);
    let origin = server.origin.clone();
    let (project_id, _) = create_project_with_video(&client, &origin, "C08 重启重放", &fixture.source_mp4).await;
    let (_, results1) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([
            {"op":"call","tool":"transcribe_audio","arguments":{"target":"source","id":"a1","language":"zh","compact":false}},
            {"op":"call","tool":"apply_edit","arguments":{
                "expected_revision":null,
                "operations":[{"op":"append","asset_id":"a1","in_frame":0,"out_frame":300}],
                "caption_ops":[{"op":"add","start_frame":120,"end_frame":150,"text":"开场字幕"}],
                "proof":"none","compact":false
            }},
            {"op":"call","tool":"apply_edit","arguments":{"speech":{"action":"speech_index_build","input":{
                "expected_revision":"v1","snapshot_id":"idx-reopen","language":"zh","compact":false
            }}}},
            {"op":"call","tool":"inspect_project","arguments":{"speech":{"action":"speech_index","input":{
                "index_snapshot":"idx-reopen","limit":20,"compact":false
            }}}}
        ]),
    )
    .await;
    let index = content_text(&call_ok(&results1, 3));
    let sentence = &index["sentences"][0];
    let edit = json!({
        "schema":"cutline.speech.v1",
        "project_id":project_id,
        "expected_revision":"v1",
        "index_snapshot":"idx-reopen",
        "request_id":"c08-reopen-req",
        "edits":[{"op":"remove_words",
            "clip":sentence["clip_id"].as_str().unwrap(),
            "first":sentence["words"][0]["word_id"].as_str().unwrap(),
            "last_inclusive":sentence["words"][1]["word_id"].as_str().unwrap()}],
        "proof":"none","compact":false
    });
    let (_, results2) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([{"op":"call","tool":"apply_edit","arguments":edit.clone()}]),
    )
    .await;
    let first = content_text(&call_ok(&results2, 0));
    let v2_id = first["commit"]["revision_id"].as_str().unwrap().to_string();
    assert_eq!(first["frames"], json!(280));
    let manifest_path = data.join("projects").join(&project_id).join("project.json");
    let manifest_before: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    let commits_path = data.join("projects").join(&project_id).join("commits.json");
    let commits_before = fs::read(&commits_path).ok();
    let save_token_op = json!([
        {"op":"save_token","path":fixture.token_path.to_string_lossy()},
        {"op":"call","tool":"apply_edit","arguments":edit}
    ]);
    // Close the server and reopen the same data directory.
    let stderr = server.stop();
    assert!(!stderr.contains("panic"), "server stderr panic: {stderr}");
    let _ = fs::remove_file(&fixture.token_path);
    let server2 = Server::start(&fixture, &data, &[], false);
    let origin2 = server2.origin.clone();
    let project_reopened = get_project(&client, &origin2, &project_id).await;
    assert_eq!(project_reopened["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(project_reopened["current"], json!(v2_id));
    let (_, results3) = run_pi_turn(
        &client,
        &origin2,
        &project_id,
        &fixture,
        save_token_op,
    )
    .await;
    let replay = content_text(&call_ok(&results3, 1));
    assert_eq!(replay["replayed"], json!(true));
    assert_eq!(replay["commit"]["replayed"], json!(true));
    assert_eq!(replay["commit"]["revision_id"], json!(v2_id));
    assert_eq!(replay["version_count"], json!(2));
    let manifest_after: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    assert_eq!(manifest_after["revisions"], manifest_before["revisions"]);
    assert_eq!(manifest_after["current"], manifest_before["current"]);
    assert_eq!(fs::read(&commits_path).ok(), commits_before);
    let old_token = fs::read_to_string(&fixture.token_path).unwrap();
    let internal_url = format!("{origin2}/api/projects/{project_id}/internal/tool");
    let (status, body) = request_json(
        &client,
        reqwest::Method::POST,
        &internal_url,
        Some(json!({"tool":"inspect_project","arguments":{"compact":true}})),
        &[("X-Cutline-Client", "local"), ("X-Cutline-Internal-Token", old_token.as_str())],
    )
    .await;
    assert_eq!(status, 403, "old token must remain invalid after restart: {body}");
    let stderr = server2.stop();
    assert!(!stderr.contains("panic"), "server stderr panic: {stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_speech_without_local_engine_reports_error_without_version() {
    let fixture = Fixture::new();
    let client = Client::new();
    let data = fixture._temp.path().join("data");
    let no_engine_python = fixture._temp.path().join("no-engine-python.py");
    write_executable(&no_engine_python, "#!/bin/sh\nexit 1\n");
    let server = Server::start(
        &fixture,
        &data,
        &[
            ("CUTLINE_PYTHON".into(), no_engine_python.to_string_lossy().into_owned()),
            ("CUTLINE_WHISPER_CLI".into(), "/nonexistent/c08-whisper-cli".into()),
            ("CUTLINE_WHISPER_BIN".into(), "/nonexistent/c08-whisper".into()),
        ],
        true,
    );
    let origin = server.origin.clone();
    let (project_id, _) = create_project_with_video(&client, &origin, "C08 无本地引擎", &fixture.source_mp4).await;
    let manifest_path = data.join("projects").join(&project_id).join("project.json");
    let (_, results1) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([
            {"op":"call","tool":"transcribe_audio","arguments":{"target":"source","id":"a1","language":"zh","compact":false}},
            {"op":"call","tool":"apply_edit","arguments":{
                "expected_revision":null,
                "operations":[{"op":"append","asset_id":"a1","in_frame":0,"out_frame":300}],
                "proof":"none","compact":false
            }}
        ]),
    )
    .await;
    let transcribe_entry = call_result(&results1, 0);
    assert_eq!(transcribe_entry["payload"]["ok"], json!(false), "transcribe must fail without local engine: {transcribe_entry}");
    assert!(transcribe_entry["payload"]["error"].as_str().is_some_and(|text| !text.is_empty()));
    call_ok(&results1, 1);
    let manifest_before: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    let commits_path = data.join("projects").join(&project_id).join("commits.json");
    let commits_before = fs::read(&commits_path).ok();
    let (_, results2) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([
            {"op":"call","tool":"apply_edit","arguments":{"speech":{"action":"speech_index_build","input":{
                "expected_revision":"v1","snapshot_id":"idx-no-engine","language":"zh","compact":false
            }}}},
            {"op":"call","tool":"inspect_project","arguments":{"speech":{"action":"speech_index","input":{
                "index_snapshot":"idx-missing","compact":true
            }}}}
        ]),
    )
    .await;
    let build_error = call_err(&results2, 0);
    assert!(
        matches!(build_error.0.as_str(), "invalid_snapshot" | "storage" | "invalid_request"),
        "unexpected no-engine build error: {build_error:?}"
    );
    assert!(build_error.1["speech_code"].is_string());
    let (missing_code, missing_details) = call_err(&results2, 1);
    assert_eq!(missing_code, "unknown_snapshot");
    assert_eq!(missing_details["reason"], json!("unknown_snapshot"));
    let manifest_after: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    assert_eq!(manifest_after["revisions"], manifest_before["revisions"]);
    assert_eq!(manifest_after["current"], manifest_before["current"]);
    assert_eq!(manifest_after["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(fs::read(&commits_path).ok(), commits_before);
    let project = get_project(&client, &origin, &project_id).await;
    assert_eq!(project["revisions"].as_array().unwrap().len(), 1);
    let stderr = server.stop();
    assert!(!stderr.contains("panic"), "server stderr panic: {stderr}");
}

async fn setup_v1_and_index(
    client: &Client,
    origin: &str,
    fixture: &Fixture,
    name: &str,
    snapshot: &str,
) -> (String, Value) {
    let (project_id, _) = create_project_with_video(client, origin, name, &fixture.source_mp4).await;
    let (_, results) = run_pi_turn(
        client,
        origin,
        &project_id,
        fixture,
        json!([
            {"op":"call","tool":"transcribe_audio","arguments":{"target":"source","id":"a1","language":"zh","compact":false}},
            {"op":"call","tool":"apply_edit","arguments":{
                "expected_revision":null,
                "operations":[{"op":"append","asset_id":"a1","in_frame":0,"out_frame":300}],
                "proof":"none","compact":false
            }},
            {"op":"call","tool":"apply_edit","arguments":{"speech":{"action":"speech_index_build","input":{
                "expected_revision":"v1","snapshot_id":snapshot,"language":"zh","compact":false
            }}}},
            {"op":"call","tool":"inspect_project","arguments":{"speech":{"action":"speech_index","input":{
                "index_snapshot":snapshot,"limit":20,"compact":false
            }}}}
        ]),
    )
    .await;
    call_ok(&results, 0);
    call_ok(&results, 1);
    call_ok(&results, 2);
    let index = content_text(&call_ok(&results, 3));
    (project_id, index)
}

fn sentence_ids(index: &Value) -> (String, Vec<String>) {
    let sentence = &index["sentences"][0];
    let clip = sentence["clip_id"].as_str().expect("clip id").to_owned();
    let words = sentence["words"]
        .as_array()
        .expect("words")
        .iter()
        .map(|word| word["word_id"].as_str().expect("word id").to_owned())
        .collect();
    (clip, words)
}

fn strict_speech_body(
    project_id: &str,
    request_id: &str,
    snapshot: &str,
    clip: &str,
    first: &str,
    last: &str,
) -> Value {
    json!({
        "schema":"cutline.speech.v1",
        "project_id": project_id,
        "expected_revision":"v1",
        "index_snapshot": snapshot,
        "request_id": request_id,
        "edits":[{"op":"remove_words","clip":clip,"first":first,"last_inclusive":last}],
        "proof":"none",
        "compact":false
    })
}

fn payload_json(payload: &Value) -> Value {
    let text = payload["content"][0]["text"].as_str().expect("text payload");
    serde_json::from_str(text).expect("payload JSON")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_slow_preview_keeps_turn_writer_blocks_edits_and_turns_then_finishes() {
    let fixture = Fixture::new();
    let client = Client::new();
    let data = fixture._temp.path().join("data");
    let marker = fixture._temp.path().join("slow-preview.marker");
    let release = fixture._temp.path().join("slow-preview.release");
    let wrapper = fixture._temp.path().join("slow-ffmpeg.sh");
    let real_ffmpeg = real_ffmpeg_path();
    write_executable(
        &wrapper,
        &format!(
            r#"#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    *preview.mp4*)
      if [ ! -f "$C08_SLOW_PREVIEW_RELEASE" ]; then
        echo $$ > "$C08_SLOW_PREVIEW_MARKER"
        while [ ! -f "$C08_SLOW_PREVIEW_RELEASE" ]; do sleep 0.02; done
      fi
      break
      ;;
  esac
done
exec "{real_ffmpeg}" "$@"
"#
        ),
    );
    // Allow setup preview to complete normally before the blocked speech preview.
    fs::write(&release, b"release-setup").unwrap();
    let env = vec![
        ("FFMPEG".into(), wrapper.to_string_lossy().into_owned()),
        (
            "C08_SLOW_PREVIEW_MARKER".into(),
            marker.to_string_lossy().into_owned(),
        ),
        (
            "C08_SLOW_PREVIEW_RELEASE".into(),
            release.to_string_lossy().into_owned(),
        ),
    ];
    let server = Server::start(&fixture, &data, &env, false);
    let origin = server.origin.clone();
    let (project_id, _) = create_project_with_video(&client, &origin, "C08 慢预览持锁", &fixture.source_mp4).await;
    let (_, results1) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([
            {"op":"call","tool":"transcribe_audio","arguments":{"target":"source","id":"a1","language":"zh","compact":false}},
            {"op":"call","tool":"apply_edit","arguments":{
                "expected_revision":null,
                "operations":[{"op":"append","asset_id":"a1","in_frame":0,"out_frame":300}],
                "caption_ops":[{"op":"add","start_frame":120,"end_frame":150,"text":"开场字幕"}],
                "proof":"none","compact":false
            }},
            {"op":"call","tool":"apply_edit","arguments":{"speech":{"action":"speech_index_build","input":{
                "expected_revision":"v1","snapshot_id":"idx-slow","language":"zh","compact":false
            }}}},
            {"op":"call","tool":"inspect_project","arguments":{"speech":{"action":"speech_index","input":{
                "index_snapshot":"idx-slow","limit":20,"compact":false
            }}}}
        ]),
    )
    .await;
    call_ok(&results1, 0);
    call_ok(&results1, 1);
    call_ok(&results1, 2);
    let index = content_text(&call_ok(&results1, 3));
    let (clip, words) = sentence_ids(&index);
    let manifest_path = data.join("projects").join(&project_id).join("project.json");

    // Arm the slow preview wrapper only for the next speech commit's preview.
    let _ = fs::remove_file(&marker);
    let _ = fs::remove_file(&release);
    let strict = strict_speech_body(&project_id, "c08-slow-preview", "idx-slow", &clip, &words[0], &words[1]);
    let ops = json!([
        {"op":"call","tool":"apply_edit","arguments":strict},
        {"op":"call","tool":"inspect_project","arguments":{"compact":true}}
    ]);
    let message = format!("C08_OPS:{}", serde_json::to_string(&ops).unwrap());
    let (status, started) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects/{project_id}/turns"),
        Some(json!({"text": message})),
    )
    .await;
    assert_eq!(status, 202, "start slow turn failed: {started}");
    let slow_turn_id = started["turns"]
        .as_array()
        .and_then(|turns| turns.last())
        .and_then(|turn| turn["id"].as_str())
        .expect("slow turn id")
        .to_owned();
    let deadline = Instant::now() + Duration::from_secs(90);
    while !marker.is_file() {
        assert!(Instant::now() < deadline, "slow preview marker never appeared");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let blocked_before = get_project(&client, &origin, &project_id).await;
    assert_eq!(blocked_before["revisions"].as_array().unwrap().len(), 2);
    let v2_id = blocked_before["revisions"][1]["id"].as_str().unwrap().to_owned();
    assert_eq!(blocked_before["current"], json!(v2_id));
    assert_eq!(blocked_before["revisions"][1]["frames"], json!(280));
    assert_eq!(blocked_before["revisions"][1]["captions"][0]["start_frame"], json!(100));
    let blocked_turn = blocked_before["turns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|turn| turn["id"].as_str() == Some(slow_turn_id.as_str()))
        .expect("slow turn");
    assert_eq!(blocked_turn["status"], json!("running"));
    assert_eq!(blocked_turn["steps"][0]["tool"], json!("apply_edit"));
    assert_eq!(blocked_turn["steps"][0]["status"], json!("running"));
    let manifest_before_blocked_edit = fs::read(&manifest_path).expect("manifest while blocked");

    let mut edited_captions = blocked_before["revisions"][1]["captions"].as_array().unwrap().clone();
    edited_captions[0]["text"] = json!("阻塞期间非法改字");
    let (status, edit_body) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects/{project_id}/edits"),
        Some(json!({
            "expected_revision": v2_id,
            "action": "captions",
            "captions": edited_captions,
        })),
    )
    .await;
    assert_eq!(status, 409, "manual edit must be rejected while Pi turn holds writer: {edit_body}");
    let (status, turn_body) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects/{project_id}/turns"),
        Some(json!({"text": "阻塞期间非法新回合"})),
    )
    .await;
    assert_eq!(status, 409, "new turn must be rejected while Pi turn holds writer: {turn_body}");
    let blocked_after = get_project(&client, &origin, &project_id).await;
    assert_eq!(blocked_after["revisions"], blocked_before["revisions"]);
    assert_eq!(blocked_after["current"], blocked_before["current"]);
    assert_eq!(blocked_after["turns"], blocked_before["turns"], "rejected calls must add no Turn/step/state");
    assert_eq!(fs::read(&manifest_path).unwrap(), manifest_before_blocked_edit);
    assert_eq!(
        blocked_after["turns"].as_array().unwrap().len(),
        blocked_before["turns"].as_array().unwrap().len()
    );

    fs::write(&release, b"release-preview").unwrap();
    let finished = wait_turn(&client, &origin, &project_id).await;
    let slow_turn = finished["turns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|turn| turn["id"].as_str() == Some(slow_turn_id.as_str()))
        .expect("finished slow turn")
        .clone();
    assert_eq!(slow_turn["status"], json!("done"), "slow turn: {slow_turn}");
    assert_eq!(slow_turn["reply"], "Pi 口播流程完成，已复用同一应用服务。");
    assert_eq!(slow_turn["usage"]["total_tokens"], json!(466));
    assert_eq!(slow_turn["steps"].as_array().unwrap().len(), 2);
    assert!(slow_turn["steps"].as_array().unwrap().iter().all(|step| step["status"] == json!("done")), "{slow_turn}");
    assert_eq!(finished["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(finished["current"], json!(v2_id));
    assert_eq!(finished["revisions"][0]["id"], finished["turns"][0]["revision"]);
    assert_eq!(finished["revisions"][1]["parent"], finished["revisions"][0]["id"]);
    assert_eq!(finished["revisions"][1]["captions"][0]["text"], json!("开场字幕"));
    assert_eq!(finished["revisions"][1]["captions"][0]["start_frame"], json!(100));
    assert_eq!(finished["revisions"][1]["captions"][0]["end_frame"], json!(130));
    assert!(finished["turns"].as_array().unwrap().iter().all(|turn| turn["status"] != json!("running")));
    assert!(finished["turns"]
        .as_array()
        .unwrap()
        .iter()
        .all(|turn| turn["steps"].as_array().is_some_and(|steps| steps.iter().all(|step| step["status"] != json!("running")))));
    let speech_record = data
        .join("projects")
        .join(&project_id)
        .join("speech")
        .join("revisions")
        .join(format!("{v2_id}.json"));
    let record: Value = serde_json::from_slice(&fs::read(&speech_record).expect("speech revision record")).unwrap();
    assert_eq!(record["request_id"], json!("c08-slow-preview"));
    assert_eq!(record["parent_revision_id"], finished["revisions"][0]["id"]);
    assert_eq!(record["revision_id"], json!(v2_id));

    let (after, results) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([{"op":"call","tool":"inspect_project","arguments":{"compact":true}}]),
    )
    .await;
    assert_eq!(results.len(), 1);
    assert_eq!(after["turns"].as_array().unwrap().len(), 3);
    assert_eq!(after["turns"][2]["status"], json!("done"));
    let stderr = server.stop();
    assert!(!stderr.contains("panic"), "server stderr panic: {stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_concurrent_same_turn_same_request_replays_once_without_losing_turn_writer() {
    let fixture = Fixture::new();
    let client = Client::new();
    let data = fixture._temp.path().join("data");
    let server = Server::start(&fixture, &data, &[], false);
    let origin = server.origin.clone();
    let (project_id, index) = setup_v1_and_index(&client, &origin, &fixture, "C08 并发同号", "idx-conc-same").await;
    let (clip, words) = sentence_ids(&index);
    let (turn_id, token) = start_wait_turn_with_token(&client, &origin, &project_id, &fixture).await;
    let internal_url = format!("{origin}/api/projects/{project_id}/internal/tool");
    let body = strict_speech_body(&project_id, "c08-conc-same", "idx-conc-same", &clip, &words[0], &words[1]);
    let started = Instant::now();
    let (first, second) = tokio::join!(
        internal_call(&client, &internal_url, &token, "apply_edit", body.clone()),
        internal_call(&client, &internal_url, &token, "apply_edit", body.clone())
    );
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(10), "concurrent speech commit must not hit 30s writer wait: {elapsed:?}");
    for (status, payload) in [&first, &second] {
        assert_eq!(*status, 200, "{payload}");
        assert_eq!(payload["ok"], json!(true), "{payload}");
        assert_ne!(payload["code"], json!("store_locked"), "{payload}");
    }
    let first_json = payload_json(&first.1);
    let second_json = payload_json(&second.1);
    assert_eq!(first_json["commit"]["revision_id"], second_json["commit"]["revision_id"]);
    assert_eq!(first_json["revision_number"], json!(2));
    assert_eq!(first_json["frames"], json!(280));
    let replayed = [
        first_json["replayed"].as_bool().unwrap(),
        second_json["replayed"].as_bool().unwrap(),
    ];
    assert_eq!(replayed.iter().filter(|flag| **flag).count(), 1, "one fresh + one replay: {first_json} / {second_json}");
    assert_eq!(first_json["version_count"], json!(2));
    assert_eq!(second_json["version_count"], json!(2));
    let project = get_project(&client, &origin, &project_id).await;
    assert_eq!(project["revisions"].as_array().unwrap().len(), 2);
    let v2_id = first_json["commit"]["revision_id"].as_str().unwrap().to_owned();
    assert_eq!(project["current"], json!(v2_id));
    let active_turn = project["turns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|turn| turn["id"].as_str() == Some(turn_id.as_str()))
        .expect("active turn");
    assert_eq!(active_turn["status"], json!("running"));
    let (status, inspect) = internal_call(&client, &internal_url, &token, "inspect_project", json!({"compact":true})).await;
    assert_eq!(status, 200, "same turn remains active after concurrent commits: {inspect}");
    assert_eq!(inspect["ok"], json!(true));
    let (status, edit_body) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects/{project_id}/edits"),
        Some(json!({
            "expected_revision": v2_id,
            "action": "captions",
            "captions": [{"id": uuid::Uuid::new_v4(), "start_frame": 0, "end_frame": 10, "text": "并发期间非法改字"}],
        })),
    )
    .await;
    assert_eq!(status, 409, "writer guard must still belong to the active turn: {edit_body}");
    let stopped = stop_active_turn(&client, &origin, &project_id, &turn_id).await;
    assert_eq!(stopped["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(stopped["current"], json!(v2_id));
    let (after, _) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([{"op":"call","tool":"inspect_project","arguments":{"compact":true}}]),
    )
    .await;
    assert_eq!(after["turns"].as_array().unwrap().last().unwrap()["status"], json!("done"));
    let stderr = server.stop();
    assert!(!stderr.contains("panic"), "server stderr panic: {stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_concurrent_same_turn_conflicting_requests_commit_only_one_and_keep_writer() {
    let fixture = Fixture::new();
    let client = Client::new();
    let data = fixture._temp.path().join("data");
    let server = Server::start(&fixture, &data, &[], false);
    let origin = server.origin.clone();

    // Scenario A: same request_id with different content -> one commit + one conflict.
    let (project_id, index) = setup_v1_and_index(&client, &origin, &fixture, "C08 并发同号异内容", "idx-conc-diff").await;
    let (clip, words) = sentence_ids(&index);
    let (turn_id, token) = start_wait_turn_with_token(&client, &origin, &project_id, &fixture).await;
    let internal_url = format!("{origin}/api/projects/{project_id}/internal/tool");
    let edit_a = strict_speech_body(&project_id, "c08-conc-conflict", "idx-conc-diff", &clip, &words[0], &words[1]);
    let edit_b = strict_speech_body(&project_id, "c08-conc-conflict", "idx-conc-diff", &clip, &words[2], &words[3]);
    let started = Instant::now();
    let (a, b) = tokio::join!(
        internal_call(&client, &internal_url, &token, "apply_edit", edit_a),
        internal_call(&client, &internal_url, &token, "apply_edit", edit_b)
    );
    assert!(started.elapsed() < Duration::from_secs(10), "same-id conflict must not wait on writer");
    let results = [a, b];
    let mut ok_payloads = Vec::new();
    let mut err_payloads = Vec::new();
    for (status, payload) in results {
        assert_eq!(status, 200, "{payload}");
        if payload["ok"] == json!(true) {
            ok_payloads.push(payload);
        } else {
            err_payloads.push(payload);
        }
    }
    assert_eq!(ok_payloads.len(), 1, "exactly one same-id request commits: {ok_payloads:?}");
    assert_eq!(err_payloads.len(), 1, "other same-id request conflicts: {err_payloads:?}");
    assert_eq!(err_payloads[0]["code"], json!("conflict"), "{err_payloads:?}");
    assert_eq!(
        err_payloads[0]["details"]["reason"],
        json!("request_id_reused_with_different_content"),
        "{err_payloads:?}"
    );
    let winner = payload_json(&ok_payloads[0]);
    let project = get_project(&client, &origin, &project_id).await;
    assert_eq!(project["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(project["current"], winner["commit"]["revision_id"]);
    let (status, inspect) = internal_call(&client, &internal_url, &token, "inspect_project", json!({"compact":true})).await;
    assert_eq!(status, 200, "{inspect}");
    assert_eq!(inspect["ok"], json!(true));
    let (status, edit_body) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects/{project_id}/edits"),
        Some(json!({
            "expected_revision": project["current"],
            "action": "captions",
            "captions": [{"id": uuid::Uuid::new_v4(), "start_frame": 0, "end_frame": 10, "text": "非法改字"}],
        })),
    )
    .await;
    assert_eq!(status, 409, "writer must remain held after concurrent conflict: {edit_body}");
    stop_active_turn(&client, &origin, &project_id, &turn_id).await;

    // Scenario B: different request_ids on the same parent -> one commit + one parent conflict.
    let (project_b, index_b) = setup_v1_and_index(&client, &origin, &fixture, "C08 并发异号同父", "idx-conc-parent").await;
    let (clip_b, words_b) = sentence_ids(&index_b);
    let (turn_b, token_b) = start_wait_turn_with_token(&client, &origin, &project_b, &fixture).await;
    let internal_url_b = format!("{origin}/api/projects/{project_b}/internal/tool");
    let edit_p1 = strict_speech_body(&project_b, "c08-conc-parent-a", "idx-conc-parent", &clip_b, &words_b[0], &words_b[1]);
    let edit_p2 = strict_speech_body(&project_b, "c08-conc-parent-b", "idx-conc-parent", &clip_b, &words_b[2], &words_b[3]);
    let started = Instant::now();
    let (p1, p2) = tokio::join!(
        internal_call(&client, &internal_url_b, &token_b, "apply_edit", edit_p1),
        internal_call(&client, &internal_url_b, &token_b, "apply_edit", edit_p2)
    );
    assert!(started.elapsed() < Duration::from_secs(10), "different-id same-parent must not wait on writer");
    let mut ok_parent = Vec::new();
    let mut err_parent = Vec::new();
    for (status, payload) in [p1, p2] {
        assert_eq!(status, 200, "{payload}");
        if payload["ok"] == json!(true) {
            ok_parent.push(payload);
        } else {
            err_parent.push(payload);
        }
    }
    assert_eq!(ok_parent.len(), 1, "exactly one same-parent request commits: {ok_parent:?}");
    assert_eq!(err_parent.len(), 1, "other same-parent request conflicts: {err_parent:?}");
    assert_eq!(err_parent[0]["code"], json!("stale_revision"), "{err_parent:?}");
    assert_eq!(err_parent[0]["details"]["reason"], json!("parent_conflict"), "{err_parent:?}");
    let winner_b = payload_json(&ok_parent[0]);
    let project_b_after = get_project(&client, &origin, &project_b).await;
    assert_eq!(project_b_after["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(project_b_after["current"], winner_b["commit"]["revision_id"]);
    let (status, inspect_b) = internal_call(&client, &internal_url_b, &token_b, "inspect_project", json!({"compact":true})).await;
    assert_eq!(status, 200, "{inspect_b}");
    assert_eq!(inspect_b["ok"], json!(true));
    stop_active_turn(&client, &origin, &project_b, &turn_b).await;
    let stderr = server.stop();
    assert!(!stderr.contains("panic"), "server stderr panic: {stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_concurrent_same_turn_pause_candidate_same_request_replays_once() {
    let fixture = Fixture::new();
    let client = Client::new();
    let data = fixture._temp.path().join("data");
    let server = Server::start(&fixture, &data, &[], false);
    let origin = server.origin.clone();
    let (project_id, _) = create_project_with_video(&client, &origin, "C08 并发停顿候选", &fixture.source_mp4).await;
    let (_, results1) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([
            {"op":"call","tool":"transcribe_audio","arguments":{"target":"source","id":"a1","language":"zh","compact":false}},
            {"op":"call","tool":"apply_edit","arguments":{
                "expected_revision":null,
                "operations":[{"op":"append","asset_id":"a1","in_frame":0,"out_frame":300}],
                "proof":"none","compact":false
            }},
            {"op":"call","tool":"apply_edit","arguments":{"speech":{"action":"speech_index_build","input":{
                "expected_revision":"v1","snapshot_id":"idx-conc-pause","compact":false
            }}}},
            {"op":"call","tool":"apply_edit","arguments":{"speech":{"action":"speech_analyze","input":{
                "expected_revision":"v1","index_snapshot":"idx-conc-pause","compact":false
            }}}}
        ]),
    )
    .await;
    call_ok(&results1, 0);
    call_ok(&results1, 1);
    call_ok(&results1, 2);
    let analysis = content_text(&call_ok(&results1, 3));
    let candidate_id = analysis["adopted_pause_candidates"][0]["candidate_id"]
        .as_str()
        .expect("pause candidate")
        .to_owned();
    let (turn_id, token) = start_wait_turn_with_token(&client, &origin, &project_id, &fixture).await;
    let internal_url = format!("{origin}/api/projects/{project_id}/internal/tool");
    let pause_action = json!({
        "speech": {
            "action": "apply_pause_candidate",
            "input": {
                "project_id": project_id,
                "expected_revision": "v1",
                "index_snapshot": "idx-conc-pause",
                "request_id": "c08-conc-pause",
                "candidate_id": candidate_id
            }
        }
    });
    let started = Instant::now();
    let (first, second) = tokio::join!(
        internal_call(&client, &internal_url, &token, "apply_edit", pause_action.clone()),
        internal_call(&client, &internal_url, &token, "apply_edit", pause_action.clone())
    );
    assert!(started.elapsed() < Duration::from_secs(10), "concurrent pause commit must not hit writer wait");
    for (status, payload) in [&first, &second] {
        assert_eq!(*status, 200, "{payload}");
        assert_eq!(payload["ok"], json!(true), "{payload}");
        assert_ne!(payload["code"], json!("store_locked"), "{payload}");
    }
    let first_json = payload_json(&first.1);
    let second_json = payload_json(&second.1);
    assert_eq!(first_json["kind"], json!("pause_trim"));
    assert_eq!(first_json["commit"]["revision_id"], second_json["commit"]["revision_id"]);
    assert_eq!(first_json["revision_number"], json!(2));
    let replayed = [
        first_json["replayed"].as_bool().unwrap(),
        second_json["replayed"].as_bool().unwrap(),
    ];
    assert_eq!(replayed.iter().filter(|flag| **flag).count(), 1, "{first_json} / {second_json}");
    let project = get_project(&client, &origin, &project_id).await;
    assert_eq!(project["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(project["current"], first_json["commit"]["revision_id"]);
    let (status, inspect) = internal_call(&client, &internal_url, &token, "inspect_project", json!({"compact":true})).await;
    assert_eq!(status, 200, "{inspect}");
    assert_eq!(inspect["ok"], json!(true));
    let (status, edit_body) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects/{project_id}/edits"),
        Some(json!({
            "expected_revision": project["current"],
            "action": "captions",
            "captions": [{"id": uuid::Uuid::new_v4(), "start_frame": 0, "end_frame": 10, "text": "非法改字"}],
        })),
    )
    .await;
    assert_eq!(status, 409, "writer must remain held after concurrent pause replay: {edit_body}");
    stop_active_turn(&client, &origin, &project_id, &turn_id).await;
    let stderr = server.stop();
    assert!(!stderr.contains("panic"), "server stderr panic: {stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_cancel_before_speech_commit_returns_cancelled_without_writing_or_burning_request() {
    let fixture = Fixture::new();
    let client = Client::new();
    let data = fixture._temp.path().join("data");
    let server = Server::start(&fixture, &data, &[], false);
    let origin = server.origin.clone();
    let (project_id, index) = setup_v1_and_index(&client, &origin, &fixture, "C08 取消零写", "idx-cancel").await;
    let (clip, words) = sentence_ids(&index);
    let marker = fixture._temp.path().join("abort-hold.marker");
    let release = fixture._temp.path().join("abort-hold.release");
    let _ = fs::remove_file(&marker);
    let _ = fs::remove_file(&release);
    let _ = fs::remove_file(&fixture.token_path);
    let ops = json!([
        {"op":"save_token","path":fixture.token_path.to_string_lossy()},
        {"op":"wait_abort_hold","marker":marker.to_string_lossy(),"release":release.to_string_lossy()}
    ]);
    let message = format!("C08_OPS:{}", serde_json::to_string(&ops).unwrap());
    let (status, started) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects/{project_id}/turns"),
        Some(json!({"text": message})),
    )
    .await;
    assert_eq!(status, 202, "start cancel-hold turn failed: {started}");
    let turn_id = started["turns"]
        .as_array()
        .and_then(|turns| turns.last())
        .and_then(|turn| turn["id"].as_str())
        .expect("cancel turn id")
        .to_owned();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let project = get_project(&client, &origin, &project_id).await;
        let ready = fixture.token_path.is_file()
            && project["turns"]
                .as_array()
                .and_then(|turns| turns.last())
                .is_some_and(|turn| {
                    turn["id"].as_str() == Some(turn_id.as_str())
                        && turn["steps"].as_array().is_some_and(|steps| !steps.is_empty())
                });
        if ready {
            break;
        }
        assert!(Instant::now() < deadline, "cancel-hold turn did not become ready");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let token = fs::read_to_string(&fixture.token_path).expect("token");
    let (status, stopped) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects/{project_id}/turns/{turn_id}/stop"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, 202, "stop cancel-hold turn failed: {stopped}");
    while !marker.is_file() {
        assert!(Instant::now() < deadline, "mock Pi did not pause after abort");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let manifest_path = data.join("projects").join(&project_id).join("project.json");
    let manifest_before: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    let commits_path = data.join("projects").join(&project_id).join("commits.json");
    let commits_before = fs::read(&commits_path).ok();
    let body = strict_speech_body(&project_id, "c08-cancelled-req", "idx-cancel", &clip, &words[0], &words[1]);
    let internal_url = format!("{origin}/api/projects/{project_id}/internal/tool");
    let (status, payload) = internal_call(&client, &internal_url, &token, "apply_edit", body).await;
    assert_eq!(status, 200, "{payload}");
    assert_eq!(payload["ok"], json!(false), "cancelled request must not execute: {payload}");
    assert_eq!(payload["code"], json!("cancelled"), "{payload}");
    assert_eq!(payload["details"]["reason"], json!("cancelled"), "{payload}");
    let manifest_after: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    assert_eq!(manifest_after["revisions"], manifest_before["revisions"]);
    assert_eq!(manifest_after["current"], manifest_before["current"]);
    assert_eq!(manifest_after["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(fs::read(&commits_path).ok(), commits_before);
    fs::write(&release, b"release-abort").unwrap();
    let stopped_project = wait_turn(&client, &origin, &project_id).await;
    let stopped_turn = stopped_project["turns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|turn| turn["id"].as_str() == Some(turn_id.as_str()))
        .expect("stopped turn");
    assert_eq!(stopped_turn["status"], json!("stopped"));
    // The cancelled request_id was not burned and commits once on a fresh turn.
    let body = strict_speech_body(&project_id, "c08-cancelled-req", "idx-cancel", &clip, &words[0], &words[1]);
    let (_, results) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([{"op":"call","tool":"apply_edit","arguments":body}]),
    )
    .await;
    let committed = content_text(&call_ok(&results, 0));
    assert_eq!(committed["revision_number"], json!(2));
    assert_eq!(committed["frames"], json!(280));
    let stderr = server.stop();
    assert!(!stderr.contains("panic"), "server stderr panic: {stderr}");
}


#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_rapid_sequential_turns_after_done_never_hit_stale_writer_409() {
    let fixture = Fixture::new();
    let client = Client::new();
    let data = fixture._temp.path().join("data");
    let server = Server::start(&fixture, &data, &[], false);
    let origin = server.origin.clone();
    let (status, created) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects"),
        Some(json!({"name": "C08 连续回合"})),
    )
    .await;
    assert_eq!(status, 201, "{created}");
    let project_id = created["id"].as_str().unwrap().to_owned();
    for round in 0..12 {
        let (project, results) = run_pi_turn(
            &client,
            &origin,
            &project_id,
            &fixture,
            json!([{"op":"call","tool":"inspect_project","arguments":{"compact":true}}]),
        )
        .await;
        assert_eq!(results.len(), 1, "round {round}");
        assert_eq!(results[0]["status"], json!(200), "round {round}: {:?}", results[0]);
        assert_eq!(project["turns"].as_array().unwrap().len(), round + 1);
        assert_eq!(project["turns"].as_array().unwrap().last().unwrap()["status"], json!("done"));
    }
    let stderr = server.stop();
    assert!(!stderr.contains("panic"), "server stderr panic: {stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_cancel_before_pause_candidate_returns_cancelled_without_writing_or_burning_request() {
    let fixture = Fixture::new();
    let client = Client::new();
    let data = fixture._temp.path().join("data");
    let server = Server::start(&fixture, &data, &[], false);
    let origin = server.origin.clone();
    let (project_id, _) = create_project_with_video(&client, &origin, "C08 取消停顿候选", &fixture.source_mp4).await;
    let (_, results1) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([
            {"op":"call","tool":"transcribe_audio","arguments":{"target":"source","id":"a1","language":"zh","compact":false}},
            {"op":"call","tool":"apply_edit","arguments":{
                "expected_revision":null,
                "operations":[{"op":"append","asset_id":"a1","in_frame":0,"out_frame":300}],
                "proof":"none","compact":false
            }},
            {"op":"call","tool":"apply_edit","arguments":{"speech":{"action":"speech_index_build","input":{
                "expected_revision":"v1","snapshot_id":"idx-cancel-pause","compact":false
            }}}},
            {"op":"call","tool":"apply_edit","arguments":{"speech":{"action":"speech_analyze","input":{
                "expected_revision":"v1","index_snapshot":"idx-cancel-pause","compact":false
            }}}}
        ]),
    )
    .await;
    call_ok(&results1, 0);
    call_ok(&results1, 1);
    call_ok(&results1, 2);
    let analysis = content_text(&call_ok(&results1, 3));
    let candidate = &analysis["adopted_pause_candidates"][0];
    let candidate_id = candidate["candidate_id"].as_str().expect("candidate id").to_owned();
    let removed = candidate["removed_source_range"].as_object().expect("removed range");
    let delta = removed["end_frame"].as_i64().unwrap() - removed["start_frame"].as_i64().unwrap();

    let marker = fixture._temp.path().join("pause-abort-hold.marker");
    let release = fixture._temp.path().join("pause-abort-hold.release");
    let _ = fs::remove_file(&marker);
    let _ = fs::remove_file(&release);
    let _ = fs::remove_file(&fixture.token_path);
    let ops = json!([
        {"op":"save_token","path":fixture.token_path.to_string_lossy()},
        {"op":"wait_abort_hold","marker":marker.to_string_lossy(),"release":release.to_string_lossy()}
    ]);
    let message = format!("C08_OPS:{}", serde_json::to_string(&ops).unwrap());
    let (status, started) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects/{project_id}/turns"),
        Some(json!({"text": message})),
    )
    .await;
    assert_eq!(status, 202, "start pause cancel-hold turn failed: {started}");
    let turn_id = started["turns"]
        .as_array()
        .and_then(|turns| turns.last())
        .and_then(|turn| turn["id"].as_str())
        .expect("turn id")
        .to_owned();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let project = get_project(&client, &origin, &project_id).await;
        let ready = fixture.token_path.is_file()
            && project["turns"]
                .as_array()
                .and_then(|turns| turns.last())
                .is_some_and(|turn| {
                    turn["id"].as_str() == Some(turn_id.as_str())
                        && turn["steps"].as_array().is_some_and(|steps| !steps.is_empty())
                });
        if ready {
            break;
        }
        assert!(Instant::now() < deadline, "pause cancel-hold turn not ready");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let token = fs::read_to_string(&fixture.token_path).expect("token");
    let (status, stopped) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects/{project_id}/turns/{turn_id}/stop"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, 202, "{stopped}");
    while !marker.is_file() {
        assert!(Instant::now() < deadline, "mock Pi did not pause after abort");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let manifest_path = data.join("projects").join(&project_id).join("project.json");
    let manifest_before: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    let commits_path = data.join("projects").join(&project_id).join("commits.json");
    let commits_before = fs::read(&commits_path).ok();
    let action = json!({
        "speech": {
            "action": "apply_pause_candidate",
            "input": {
                "project_id": project_id,
                "expected_revision": "v1",
                "index_snapshot": "idx-cancel-pause",
                "request_id": "c08-cancelled-pause",
                "candidate_id": candidate_id
            }
        }
    });
    let internal_url = format!("{origin}/api/projects/{project_id}/internal/tool");
    let (status, payload) = internal_call(&client, &internal_url, &token, "apply_edit", action.clone()).await;
    assert_eq!(status, 200, "{payload}");
    assert_eq!(payload["ok"], json!(false), "{payload}");
    assert_eq!(payload["code"], json!("cancelled"), "{payload}");
    assert_eq!(payload["details"]["reason"], json!("cancelled"), "{payload}");
    let manifest_after: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    assert_eq!(manifest_after["revisions"], manifest_before["revisions"]);
    assert_eq!(manifest_after["current"], manifest_before["current"]);
    assert_eq!(manifest_after["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(fs::read(&commits_path).ok(), commits_before);

    fs::write(&release, b"release-pause-abort").unwrap();
    let stopped_project = wait_turn(&client, &origin, &project_id).await;
    let stopped_turn = stopped_project["turns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|turn| turn["id"].as_str() == Some(turn_id.as_str()))
        .expect("stopped turn");
    assert_eq!(stopped_turn["status"], json!("stopped"));
    let (_, results2) = run_pi_turn(
        &client,
        &origin,
        &project_id,
        &fixture,
        json!([{"op":"call","tool":"apply_edit","arguments":action}]),
    )
    .await;
    let committed = content_text(&call_ok(&results2, 0));
    assert_eq!(committed["kind"], json!("pause_trim"));
    assert_eq!(committed["revision_number"], json!(2));
    assert_eq!(committed["frames"], json!(300 - delta));
    let stderr = server.stop();
    assert!(!stderr.contains("panic"), "server stderr panic: {stderr}");
}

async fn start_slow_partial_upload(data: &std::path::Path, project_id: &str, port: u16) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt as _;
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect slow upload");
    let body_prefix = b"--c08boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"slow.mp4\"\r\nContent-Type: video/mp4\r\n\r\nPARTIAL";
    let headers = format!(
        "POST /api/projects/{project_id}/assets HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Cutline-Client: local\r\nContent-Type: multipart/form-data; boundary=c08boundary\r\nContent-Length: 1000000\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(headers.as_bytes()).await.expect("write upload headers");
    stream.write_all(body_prefix).await.expect("write upload prefix");
    stream.flush().await.expect("flush upload");
    let media_dir = data.join("projects").join(project_id).join("media");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut incoming = false;
        if let Ok(entries) = fs::read_dir(&media_dir) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(".incoming-") {
                    incoming = true;
                    break;
                }
            }
        }
        if incoming {
            break;
        }
        assert!(Instant::now() < deadline, "slow upload did not start in handler");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    stream
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_prompt_terminal_wait_is_per_workspace_not_blocked_by_other_project_turn_or_upload() {
    let fixture = Fixture::new();
    let client = Client::new();
    let data = fixture._temp.path().join("data");
    let server = Server::start(&fixture, &data, &[], false);
    let origin = server.origin.clone();
    let port: u16 = origin.rsplit(':').next().unwrap().parse().expect("server port");

    // Project A has a completed (terminal) Pi turn, then its writer is held by
    // a non-turn slow multipart upload.
    let (project_a, _) = create_project_with_video(&client, &origin, "C08 等待隔离 A", &fixture.source_mp4).await;
    let (a_after_setup, results_a) = run_pi_turn(
        &client,
        &origin,
        &project_a,
        &fixture,
        json!([{"op":"call","tool":"inspect_project","arguments":{"compact":true}}]),
    )
    .await;
    assert_eq!(results_a.len(), 1);
    assert_eq!(a_after_setup["turns"].as_array().unwrap().len(), 1);
    assert_eq!(a_after_setup["turns"][0]["status"], json!("done"));

    // Project B has an active long-waiting Pi turn holding its own writer.
    let (status, created_b) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects"),
        Some(json!({"name": "C08 等待隔离 B"})),
    )
    .await;
    assert_eq!(status, 201, "{created_b}");
    let project_b = created_b["id"].as_str().unwrap().to_owned();
    let (b_turn_id, _b_token) = start_wait_turn_with_token(&client, &origin, &project_b, &fixture).await;

    let slow_upload = start_slow_partial_upload(&data, &project_a, port).await;

    // A's own previous turn is terminal and has no live turn holding (cleanup
    // done); writer is occupied by the non-turn upload, while B's Pi turn is
    // active. A /turns must fail fast, not wait on B or on the 5s bound.
    let a_before = get_project(&client, &origin, &project_a).await;
    let started = Instant::now();
    let (status, body_a) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects/{project_a}/turns"),
        Some(json!({"text": "A 上传占用期间非法回合"})),
    )
    .await;
    let a_elapsed = started.elapsed();
    assert_eq!(status, 409, "A /turns must be 409 while upload holds writer: {body_a}");
    assert!(
        a_elapsed < Duration::from_millis(500),
        "A /turns must not wait 5s for unrelated B turn: {a_elapsed:?}"
    );
    let a_after = get_project(&client, &origin, &project_a).await;
    assert_eq!(a_after["turns"], a_before["turns"]);
    assert_eq!(a_after["revisions"], a_before["revisions"]);

    // B's own active turn still rejects a second /turns immediately.
    let b_before = get_project(&client, &origin, &project_b).await;
    let started = Instant::now();
    let (status, body_b) = http_json(
        &client,
        reqwest::Method::POST,
        &format!("{origin}/api/projects/{project_b}/turns"),
        Some(json!({"text": "B 运行中非法回合"})),
    )
    .await;
    let b_elapsed = started.elapsed();
    assert_eq!(status, 409, "B second turn must be 409: {body_b}");
    assert!(b_elapsed < Duration::from_millis(500), "B second turn must reject fast: {b_elapsed:?}");
    let b_after = get_project(&client, &origin, &project_b).await;
    assert_eq!(b_after["turns"], b_before["turns"]);

    // Abort slow upload (release non-turn writer) and stop B turn, then A can
    // start and complete a new turn normally.
    drop(slow_upload);
    let media_dir = data.join("projects").join(&project_a).join("media");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let leftover = fs::read_dir(&media_dir).ok().is_some_and(|entries| {
            entries.flatten().any(|entry| {
                entry.file_name().to_string_lossy().starts_with(".incoming-")
            })
        });
        if !leftover {
            break;
        }
        assert!(Instant::now() < deadline, "aborted upload did not release writer/temp");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    stop_active_turn(&client, &origin, &project_b, &b_turn_id).await;
    let (a_done, results) = run_pi_turn(
        &client,
        &origin,
        &project_a,
        &fixture,
        json!([{"op":"call","tool":"inspect_project","arguments":{"compact":true}}]),
    )
    .await;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["status"], json!(200));
    assert_eq!(a_done["turns"].as_array().unwrap().last().unwrap()["status"], json!("done"));
    assert_eq!(a_done["turns"].as_array().unwrap().len(), 2);
    let stderr = server.stop();
    assert!(!stderr.contains("panic"), "server stderr panic: {stderr}");
}
