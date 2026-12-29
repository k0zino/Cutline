//! C06: real stdio MCP speech workflow (K5 mapping) with synthetic media and
//! an offline transcription substitute. No network, model download, paid API
//! or human listening result is claimed by these tests.

#![cfg(unix)]

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead as _, BufReader, Read as _, Write as _},
    net::TcpStream,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use cutline::session::transport::owner::OwnerClient;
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

struct MediaFixture {
    _temp: tempfile::TempDir,
    workspace: PathBuf,
    data: PathBuf,
    source_mp4: PathBuf,
    beep_wav: PathBuf,
    whisper_json: PathBuf,
    whisper_py: PathBuf,
    model: PathBuf,
}

impl MediaFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(&workspace).expect("workspace");
        let data = temp.path().join("data");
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
        let beep_wav = temp.path().join("beep.wav");
        run_ffmpeg(&[
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:duration=1",
            beep_wav.to_str().expect("utf8 beep"),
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
                    "words": words(&[
                        ("结束", 230, 255),
                        ("语", 255, 285),
                    ]),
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
        Self {
            _temp: temp,
            workspace,
            data,
            source_mp4,
            beep_wav,
            whisper_json,
            whisper_py,
            model,
        }
    }

    fn folder(&self) -> String {
        self.workspace
            .canonicalize()
            .expect("canonical workspace")
            .to_str()
            .expect("utf8 workspace")
            .to_string()
    }

    fn envs(&self) -> Vec<(String, String)> {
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

    fn manifest_path(&self, project_id: &str) -> PathBuf {
        self.data
            .join("projects")
            .join(project_id)
            .join("project.json")
    }

    fn manifest_bytes(&self, project_id: &str) -> Vec<u8> {
        fs::read(self.manifest_path(project_id)).expect("read manifest")
    }

    fn manifest(&self, project_id: &str) -> Value {
        serde_json::from_slice(&self.manifest_bytes(project_id)).expect("parse manifest")
    }

    fn workspace_dir(&self, project_id: &str) -> PathBuf {
        self.data.join("projects").join(project_id)
    }

    fn snapshot_tree(&self, root: &Path) -> BTreeMap<String, Vec<u8>> {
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
}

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
    fn expect_ok(self, what: &str) -> (Value, Vec<Value>) {
        match self {
            Self::Tool { is_error: false, payload, content } if payload["ok"] == json!(true) => {
                (payload, content)
            }
            other => panic!("{what}: expected ok tool result, got {other:?}"),
        }
    }

    fn expect_error(self, allowed: &[&str], what: &str) -> (Value, Vec<Value>) {
        match self {
            Self::Tool { is_error: true, payload, content } => {
                let code = payload["error"]["code"].as_str().unwrap_or("");
                assert!(
                    allowed.contains(&code),
                    "{what}: expected {allowed:?}, got code={code:?} payload={payload}"
                );
                (payload, content)
            }
            other => panic!("{what}: expected structured error {allowed:?}, got {other:?}"),
        }
    }

    fn expect_rpc_error(self, code: i64, what: &str) {
        match self {
            Self::Rpc { code: actual, message } => {
                assert_eq!(actual, code, "{what}: rpc error message={message}");
            }
            other => panic!("{what}: expected JSON-RPC error {code}, got {other:?}"),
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
    fn spawn(fixture: &MediaFixture) -> Self {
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
        for (key, value) in fixture.envs() {
            command.env(key, value);
        }
        command
            .arg("mcp")
            .arg("serve")
            .arg("--data")
            .arg(&fixture.data)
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
                        let text = line.trim_end_matches(['\n', '\r']).to_string();
                        if tx.send(text).is_err() {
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

    fn rpc_call(&mut self, method: &str, params: Value) -> Value {
        assert!(Instant::now() < self.deadline, "MCP total deadline exceeded");
        let id = self.next_id;
        self.next_id += 1;
        self.write_value(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        let wait = self
            .deadline
            .saturating_duration_since(Instant::now())
            .min(REQUEST_TIMEOUT);
        let line = self.lines.recv_timeout(wait).expect("wait MCP response");
        let value: Value = serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("stdout not JSON ({error}): {line}"));
        assert_eq!(value["id"], json!(id), "response id mismatch: {value}");
        value
    }

    fn initialize(&mut self) {
        let response = self.rpc_call(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "c06-flow", "version": "0"}
            }),
        );
        assert!(
            response.get("error").is_none(),
            "initialize failed: {response}"
        );
        assert_eq!(response["result"]["serverInfo"]["name"], json!("cutline"));
        self.write_value(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }));
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Reply {
        let response = self.rpc_call(
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        );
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

    fn project_task(&mut self, folder: &str, action: &str, input: Option<Value>, job: bool) -> Reply {
        let mut arguments = json!({"folder": folder, "action": action});
        if let Some(input) = input {
            arguments["input"] = input;
        }
        if job {
            arguments["job"] = json!(true);
        }
        self.tool("project_task", arguments)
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

struct ProjectFixture {
    project_id: String,
    folder: String,
    v1_id: String,
}

fn open_project(client: &mut McpClient, workspace: &str) -> (String, Value) {
    let reply = client
        .project_task(workspace, "open", None, false)
        .expect_ok("open")
        .0;
    (
        reply["project"]["id"].as_str().expect("project id").to_string(),
        reply,
    )
}

fn create_v1_with_media(fixture: &MediaFixture, client: &mut McpClient) -> ProjectFixture {
    let folder = fixture.folder();
    let (project_id, opened) = open_project(client, &folder);
    assert_eq!(opened["result"]["created"], json!(true));
    assert_eq!(opened["result"]["version_count"], json!(0));

    // Empty project: no timeline must be explained clearly with zero writes.
    let manifest_before = fixture.manifest_bytes(&project_id);
    let tree_before = fixture.snapshot_tree(&fixture.workspace);
    let (empty_err, _) = client
        .project_task(
            &folder,
            "speech_index_build",
            Some(json!({
                "project_id": project_id,
                "expected_revision": null,
                "snapshot_id": "should-not-exist",
                "compact": true,
            })),
            false,
        )
        .expect_error(&["revision_not_found"], "empty timeline index build");
    assert_eq!(empty_err["error"]["details"]["reason"], json!("no_timeline"));
    assert_eq!(fixture.manifest_bytes(&project_id), manifest_before);
    assert_eq!(fixture.snapshot_tree(&fixture.workspace), tree_before);
    assert!(!fixture
        .workspace_dir(&project_id)
        .join("speech")
        .exists());

    fs::copy(&fixture.source_mp4, fixture.workspace.join("clip.mp4")).expect("copy clip");
    fs::copy(&fixture.beep_wav, fixture.workspace.join("beep.wav")).expect("copy beep");
    let (imported_video, _) = client
        .project_task(
            &folder,
            "import",
            Some(json!({"kind": "video", "path": "clip.mp4"})),
            false,
        )
        .expect_ok("import video");
    assert_eq!(imported_video["result"]["alias"], json!("a1"));
    assert_eq!(imported_video["result"]["asset"]["frames"], json!(300));
    assert_eq!(imported_video["result"]["asset"]["has_audio"], json!(true));
    let (imported_sound, _) = client
        .project_task(
            &folder,
            "import",
            Some(json!({"kind": "sound", "path": "beep.wav"})),
            false,
        )
        .expect_ok("import sound");
    assert_eq!(imported_sound["result"]["alias"], json!("s1"));

    // Source transcript through the real MCP transcribe action using the offline
    // faster-whisper substitute.
    let (transcript_reply, _) = client
        .project_task(
            &folder,
            "transcribe",
            Some(json!({
                "target": "source",
                "id": "a1",
                "language": "zh",
                "force": false,
                "compact": false,
            })),
            false,
        )
        .expect_ok("transcribe source");
    let segments = transcript_reply["result"]["transcript"]["segments"]
        .as_array()
        .expect("transcript segments");
    assert_eq!(segments.len(), 3);
    assert_eq!(segments[0]["words"].as_array().map(Vec::len), Some(7));

    // Create the initial explicit version with caption + effect cue.
    let (v1_reply, _) = client
        .project_task(
            &folder,
            "apply_edit",
            Some(json!({
                "project_id": project_id,
                "request_id": "speech-flow-v1",
                "expected_revision": null,
                "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 300}],
                "caption_ops": [{"op": "add", "start_frame": 120, "end_frame": 150, "text": "开场字幕"}],
                "cue_ops": [{
                    "op": "add",
                    "sound_id": "s1",
                    "role": "effect",
                    "at_ms": 9600,
                    "duration_ms": 1000,
                    "gain_db": -12.0
                }],
                "proof": "none",
                "compact": true
            })),
            false,
        )
        .expect_ok("create v1");
    let v1_id = v1_reply["commit"]["revision_id"].as_str().expect("v1 id").to_string();
    assert_eq!(v1_reply["commit"]["revision_number"], json!(1));
    assert_eq!(v1_reply["commit"]["replayed"], json!(false));
    assert_eq!(v1_reply["commit"]["preview_state"], json!("playable"));
    let manifest = fixture.manifest(&project_id);
    assert_eq!(manifest["revisions"].as_array().map(Vec::len), Some(1));
    assert_eq!(manifest["revisions"][0]["frames"], json!(300));
    assert_eq!(manifest["revisions"][0]["captions"][0]["start_frame"], json!(120));
    assert_eq!(manifest["revisions"][0]["captions"][0]["end_frame"], json!(150));
    assert_eq!(manifest["revisions"][0]["mix"]["cues"][0]["at_ms"], json!(9600));
    ProjectFixture { project_id, folder, v1_id }
}

fn speech_edit_input(
    project_id: &str,
    request_id: &str,
    expected_revision: &str,
    index_snapshot: &str,
    edits: Value,
) -> Value {
    json!({
        "schema": "cutline.speech.v1",
        "project_id": project_id,
        "expected_revision": expected_revision,
        "index_snapshot": index_snapshot,
        "request_id": request_id,
        "edits": edits,
    })
}

fn wait_job(client: &mut McpClient, folder: &str, job_id: &str) -> Value {
    let started = Instant::now();
    loop {
        let (job, _) = client
            .project_task(folder, "job_status", Some(json!({"job_id": job_id})), false)
            .expect_ok("job_status");
        let state = job["state"].as_str().unwrap_or("");
        if matches!(state, "completed" | "failed" | "cancelled") {
            return job;
        }
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "job {job_id} did not finish: {job}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn speech_flow_s01_s02_restore_review_audition_and_reopen() {
    let fixture = MediaFixture::new();
    let mut client = McpClient::spawn(&fixture);
    let project = create_v1_with_media(&fixture, &mut client);
    let pid = project.project_id.clone();
    let folder = project.folder.clone();
    let v1_id = project.v1_id.clone();

    // 1) Build index from the explicit v1 through real MCP; no frame numbers.
    let (index_build, _) = client
        .project_task(
            &folder,
            "speech_index_build",
            Some(json!({
                "project_id": pid,
                "expected_revision": "v1",
                "snapshot_id": "idx-v1",
                "language": "zh",
                "compact": false
            })),
            false,
        )
        .expect_ok("build index v1");
    assert_eq!(index_build["result"]["snapshot_id"], json!("idx-v1"));
    assert_eq!(index_build["result"]["revision_id"], json!(v1_id));
    assert_eq!(index_build["result"]["revision_number"], json!(1));
    assert_eq!(index_build["result"]["document"]["clips"], json!(1));
    assert_eq!(index_build["result"]["document"]["sentences"], json!(3));
    assert_eq!(index_build["result"]["document"]["gap_count"], json!(0));
    assert_eq!(manifest_bytes_id(&fixture, &pid).len(), fixture.manifest_bytes(&pid).len());

    let manifest_before_index_read = fixture.manifest_bytes(&pid);
    let (index_page, _) = client
        .project_task(
            &folder,
            "speech_index",
            Some(json!({
                "index_snapshot": "idx-v1",
                "offset": 0,
                "limit": 10,
                "compact": false
            })),
            false,
        )
        .expect_ok("read index v1");
    assert_eq!(fixture.manifest_bytes(&pid), manifest_before_index_read);
    assert_eq!(index_page["result"]["freshness"]["fresh"], json!(true));
    assert_eq!(index_page["result"]["total_sentences"], json!(3));
    assert_eq!(index_page["result"]["total_words"], json!(14));
    let sentence = index_page["result"]["sentences"]
        .as_array()
        .expect("sentences")
        .iter()
        .find(|sentence| {
            sentence["body_text"]
                .as_str()
                .is_some_and(|text| text.contains("我们今天") && text.matches("我们今天").count() == 2)
        })
        .expect("repeated sentence")
        .clone();
    let clip_id = sentence["clip_id"].as_str().expect("clip id").to_string();
    let words = sentence["words"].as_array().expect("words");
    assert_eq!(words.len(), 7);
    assert_eq!(words[0]["text"], json!("我们"));
    assert_eq!(words[1]["text"], json!("今天"));
    let first_word = words[0]["word_id"].as_str().unwrap().to_string();
    let second_word = words[1]["word_id"].as_str().unwrap().to_string();

    // Compact read returns bounded text and does not write project.json.
    let (compact_index, _) = client
        .project_task(
            &folder,
            "speech_index",
            Some(json!({
                "index_snapshot": "idx-v1",
                "limit": 1,
                "compact": true
            })),
            false,
        )
        .expect_ok("compact index read");
    assert!(compact_index["result"].as_str().is_some_and(|text| text.contains("total_sentences=3")));
    assert_eq!(fixture.manifest_bytes(&pid), manifest_before_index_read);

    // 2) S01: strict cutline.speech.v1 remove_words deletes ONLY the first
    // two words of the chosen clip sentence (second occurrence preserved).
    let s01_input = speech_edit_input(
        &pid,
        "req-speech-s01",
        "v1",
        "idx-v1",
        json!([{
            "op": "remove_words",
            "clip": clip_id,
            "first": first_word,
            "last_inclusive": second_word
        }]),
    );
    let manifest_before_s01 = fixture.manifest_bytes(&pid);
    let (s01, _) = client
        .project_task(&folder, "apply_edit", Some(s01_input.clone()), false)
        .expect_ok("speech remove_words");
    assert_eq!(s01["action"], json!("apply_edit"));
    assert_eq!(s01["commit"]["committed"], json!(true));
    assert_eq!(s01["commit"]["replayed"], json!(false));
    assert_eq!(s01["commit"]["revision_number"], json!(2));
    assert_eq!(s01["commit"]["preview_state"], json!("playable"));
    assert_eq!(s01["result"]["kind"], json!("speech_edit"));
    assert_eq!(s01["result"]["frames"], json!(280));
    assert_eq!(s01["result"]["seams_repaired"], json!(false));
    assert_ne!(fixture.manifest_bytes(&pid), manifest_before_s01);
    let v2_id = s01["commit"]["revision_id"].as_str().unwrap().to_string();
    let manifest_v2 = fixture.manifest(&pid);
    assert_eq!(manifest_v2["revisions"].as_array().map(Vec::len), Some(2));
    assert_eq!(manifest_v2["revisions"][1]["parent"], json!(v1_id));
    assert_eq!(manifest_v2["revisions"][1]["frames"], json!(280));
    let clips_v2 = manifest_v2["revisions"][1]["clips"].as_array().unwrap();
    assert_eq!(clips_v2.len(), 2);
    assert_eq!(
        (clips_v2[0]["in_frame"].as_i64(), clips_v2[0]["out_frame"].as_i64()),
        (Some(0), Some(5))
    );
    assert_eq!(
        (clips_v2[1]["in_frame"].as_i64(), clips_v2[1]["out_frame"].as_i64()),
        (Some(25), Some(300))
    );
    // Caption/effect shifted earlier by exactly the 20 removed frames.
    assert_eq!(manifest_v2["revisions"][1]["captions"][0]["start_frame"], json!(100));
    assert_eq!(manifest_v2["revisions"][1]["captions"][0]["end_frame"], json!(130));
    assert_eq!(manifest_v2["revisions"][1]["mix"]["cues"][0]["at_ms"], json!(8800));

    // Child index v2 keeps the second occurrence and has no deleted-word overlap.
    let (_, _) = client
        .project_task(
            &folder,
            "speech_index_build",
            Some(json!({
                "project_id": pid,
                "expected_revision": "v2",
                "snapshot_id": "idx-v2",
                "language": "zh"
            })),
            false,
        )
        .expect_ok("build index v2");
    let (index_v2, _) = client
        .project_task(
            &folder,
            "speech_index",
            Some(json!({"index_snapshot": "idx-v2", "limit": 20})),
            false,
        )
        .expect_ok("read index v2");
    let sentences_v2 = index_v2["result"]["sentences"].as_array().unwrap();
    let remaining = sentences_v2
        .iter()
        .find(|sentence| {
            sentence["body_text"]
                .as_str()
                .is_some_and(|text| text.contains("我们今天讲三个问题"))
        })
        .expect("remaining complete phrase");
    let remaining_words = remaining["words"].as_array().unwrap();
    assert!(remaining["body_text"].as_str().is_some_and(|text| text.contains("我们今天讲三个问题")));
    for word in remaining_words {
        let start = word["source_range"]["start_frame"].as_i64().unwrap();
        assert!(start >= 25, "deleted first occurrence leaked back: {word}");
    }
    assert!(sentences_v2.iter().all(|sentence| {
        sentence["words"].as_array().map_or(true, |words| {
            words.iter().all(|word| {
                let range = &word["source_range"];
                let (s, e) = (
                    range["start_frame"].as_i64().unwrap_or(0),
                    range["end_frame"].as_i64().unwrap_or(0),
                );
                !(s < 25 && e > 5)
            })
        })
    }));

    // Presentation-only replay: compact + proof image from fixed existing
    // preview returns the same original commit/version without a new edit.
    let mut presentation_replay = s01_input.clone();
    presentation_replay["compact"] = json!(true);
    presentation_replay["proof"] = json!("changed");
    let (presentation_payload, presentation_content) = client
        .project_task(&folder, "apply_edit", Some(presentation_replay), false)
        .expect_ok("speech replay compact with proof image");
    assert_eq!(presentation_payload["commit"]["replayed"], json!(true));
    assert_eq!(presentation_payload["commit"]["revision_id"], json!(v2_id));
    assert_eq!(presentation_payload["commit"]["revision_number"], json!(2));
    assert!(presentation_payload["result"].as_str().is_some_and(|text| text.contains("Proof frames:")));
    assert!(presentation_content.iter().any(|block| block["type"] == json!("image")));
    assert_eq!(fixture.manifest(&pid)["revisions"].as_array().map(Vec::len), Some(2));

    // Replay same request id returns the same commit; delete seam record first
    // to independently verify missing-record repair.
    let record_path = fixture
        .workspace_dir(&pid)
        .join("speech/revisions")
        .join(format!("{v2_id}.json"));
    assert!(record_path.is_file(), "speech revision record exists");
    fs::remove_file(&record_path).expect("delete seam record");
    let manifest_after_replay = fixture.manifest_bytes(&pid);
    let (replay, _) = client
        .project_task(&folder, "apply_edit", Some(s01_input.clone()), false)
        .expect_ok("replay speech remove_words");
    assert_eq!(replay["commit"]["replayed"], json!(true));
    assert_eq!(replay["commit"]["revision_id"], json!(v2_id));
    assert_eq!(replay["result"]["replayed"], json!(true));
    assert_eq!(replay["result"]["seams_repaired"], json!(true));
    assert_eq!(replay["result"]["version_count"], json!(2));
    assert!(record_path.is_file(), "missing record was repaired");
    // manifest may differ only by Turn/last_active? Replay must not add versions.
    assert_eq!(
        fixture.manifest(&pid)["revisions"].as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(fixture.manifest_bytes(&pid), manifest_after_replay);

    // 3) Failure/zero-commit matrix: wrong clip, stale index, mixed manual
    // fields, wrong/mixed restore join. Each leaves manifest/version count intact.
    let manifest_guard = fixture.manifest_bytes(&pid);
    let (wrong_clip, _) = client
        .project_task(
            &folder,
            "apply_edit",
            Some(speech_edit_input(
                &pid,
                "req-wrong-clip",
                "v2",
                "idx-v2",
                json!([{
                    "op": "remove_words",
                    "clip": "c999",
                    "first": first_word,
                    "last_inclusive": second_word
                }]),
            )),
            false,
        )
        .expect_error(&["invalid_request", "corrupt_record"], "wrong clip");
    assert!(wrong_clip["error"]["details"]["speech_error_code"].is_string());
    assert_eq!(fixture.manifest_bytes(&pid), manifest_guard);

    let (stale_index, _) = client
        .project_task(
            &folder,
            "apply_edit",
            Some(speech_edit_input(
                &pid,
                "req-stale-index",
                "v2",
                "idx-v1",
                json!([{
                    "op": "remove_words",
                    "clip": clip_id,
                    "first": first_word,
                    "last_inclusive": second_word
                }]),
            )),
            false,
        )
        .expect_error(&["stale_revision", "stale_snapshot", "parent_conflict"], "stale index");
    assert!(stale_index["error"]["details"]["reason"].is_string());
    assert_eq!(fixture.manifest_bytes(&pid), manifest_guard);

    let (missing_index, _) = client
        .project_task(
            &folder,
            "apply_edit",
            Some(speech_edit_input(
                &pid,
                "req-missing-index",
                "v2",
                "idx-does-not-exist",
                json!([{
                    "op": "remove_words",
                    "clip": clip_id,
                    "first": first_word,
                    "last_inclusive": second_word
                }]),
            )),
            false,
        )
        .expect_error(&["unknown_snapshot"], "missing index");
    assert_eq!(missing_index["error"]["details"]["reason"], json!("unknown_snapshot"));
    assert_eq!(fixture.manifest_bytes(&pid), manifest_guard);

    let mut mixed = speech_edit_input(
        &pid,
        "req-mixed-manual",
        "v2",
        "idx-v2",
        json!([{
            "op": "remove_words",
            "clip": clip_id,
            "first": first_word,
            "last_inclusive": second_word
        }]),
    );
    mixed["operations"] = json!([{"op": "remove_range", "start_frame": 0, "end_frame": 1}]);
    client
        .project_task(&folder, "apply_edit", Some(mixed), false)
        .expect_rpc_error(-32602, "mixed manual protocol rejected");
    assert_eq!(fixture.manifest_bytes(&pid), manifest_guard);

    // 4) S02: natural analysis auto-builds local acoustic audio windows from
    // the source transcript + real local audio silence (no user frame numbers).
    let (analysis, _) = client
        .project_task(
            &folder,
            "speech_analyze",
            Some(json!({
                "project_id": pid,
                "expected_revision": "v2",
                "index_snapshot": "idx-v2",
                "mode": "natural",
                "compact": false
            })),
            false,
        )
        .expect_ok("speech analyze v2");
    let analysis_id = analysis["result"]["analysis_id"].as_str().unwrap().to_string();
    let pauses = analysis["result"]["adopted_pause_candidates"]
        .as_array()
        .expect("pause candidates");
    assert!(
        pauses.len() >= 2,
        "expected two pure pause candidates, got {pauses:?}; gaps={:?}",
        analysis["result"]["evidence_gaps"]
    );
    let first_pause = pauses
        .iter()
        .min_by_key(|candidate| {
            candidate["timeline_range"]["start_frame"]
                .as_i64()
                .unwrap_or(i64::MAX)
        })
        .expect("first pause")
        .clone();
    let pause_candidate_id = first_pause["candidate_id"].as_str().unwrap().to_string();
    let second_pause = pauses
        .iter()
        .max_by_key(|candidate| {
            candidate["timeline_range"]["start_frame"]
                .as_i64()
                .unwrap_or(i64::MIN)
        })
        .expect("second pause")
        .clone();
    assert!(first_pause["removed_source_range"]["end_frame"].as_i64()
        > first_pause["removed_source_range"]["start_frame"].as_i64());
    let probe_removed = first_pause["removed_source_range"].clone();
    let probe_source_from = probe_removed["start_frame"].as_i64().unwrap();
    let probe_source_to = probe_removed["end_frame"].as_i64().unwrap();
    assert!(probe_source_from >= 60 && probe_source_to <= 115, "first pause source {probe_removed}");

    // Candidates read-only pagination returns the same candidates.
    let (candidates, _) = client
        .project_task(
            &folder,
            "speech_candidates",
            Some(json!({
                "index_snapshot": "idx-v2",
                "analysis_id": analysis_id,
                "kind": "pause",
                "offset": 0,
                "limit": 10
            })),
            false,
        )
        .expect_ok("speech candidates");
    assert_eq!(candidates["result"]["total"].as_u64().unwrap() as usize, pauses.len());
    assert!(candidates["result"]["items"].as_array().unwrap().iter().any(|item| {
        item["candidate"]["candidate_id"] == json!(pause_candidate_id)
    }));

    // Apply the first pure pause candidate (shorten it) -> v3.
    let pause_input = json!({
        "project_id": pid,
        "expected_revision": "v2",
        "index_snapshot": "idx-v2",
        "request_id": "req-pause-trim",
        "candidate_id": pause_candidate_id,
    });
    let manifest_v2 = fixture.manifest(&pid);
    let (pause_reply, _) = client
        .project_task(&folder, "apply_pause_candidate", Some(pause_input.clone()), false)
        .expect_ok("apply pause candidate");
    assert_eq!(pause_reply["action"], json!("apply_pause_candidate"));
    assert_eq!(pause_reply["commit"]["committed"], json!(true));
    assert_eq!(pause_reply["commit"]["replayed"], json!(false));
    assert_eq!(pause_reply["commit"]["revision_number"], json!(3));
    assert_eq!(pause_reply["commit"]["preview_state"], json!("playable"));
    assert_eq!(pause_reply["result"]["kind"], json!("pause_trim"));
    let v3_id = pause_reply["commit"]["revision_id"].as_str().unwrap().to_string();
    let pause_seam = pause_reply["result"]["pause_seam"].clone();
    assert_eq!(pause_reply["result"]["parent_revision_id"], json!(v2_id));
    assert!(pause_seam["left_clip_uuid"].as_str().is_some());
    assert!(pause_seam["right_clip_uuid"].as_str().is_some());
    let removed_source = pause_seam["removed_source_range"].clone();
    let delta = removed_source["end_frame"].as_i64().unwrap() - removed_source["start_frame"].as_i64().unwrap();
    assert!(delta > 0, "pause removed delta {removed_source}");
    let manifest_v3 = fixture.manifest(&pid);
    assert_eq!(manifest_v3["revisions"].as_array().map(Vec::len), Some(3));
    assert_eq!(manifest_v3["revisions"][2]["parent"], json!(v2_id));
    assert_eq!(manifest_v3["revisions"][2]["frames"], json!(280 - delta));
    // Caption and effect cue move only by the real removed duration.
    let cap2 = &manifest_v2["revisions"][1]["captions"][0];
    let cap3 = &manifest_v3["revisions"][2]["captions"][0];
    assert_eq!(cap3["text"], cap2["text"]);
    assert_eq!(
        cap3["start_frame"].as_i64().unwrap(),
        cap2["start_frame"].as_i64().unwrap() - delta
    );
    assert_eq!(
        cap3["end_frame"].as_i64().unwrap(),
        cap2["end_frame"].as_i64().unwrap() - delta
    );
    let cue2 = manifest_v2["revisions"][1]["mix"]["cues"][0].clone();
    let cue3 = manifest_v3["revisions"][2]["mix"]["cues"][0].clone();
    assert_eq!(cue3["role"], cue2["role"]);
    assert_eq!(
        cue3["at_ms"].as_i64().unwrap(),
        cue2["at_ms"].as_i64().unwrap() - delta * 40
    );
    // The second pause remains untouched in the timeline/source.
    assert!(second_pause["removed_source_range"]["start_frame"].as_i64().unwrap()
        > removed_source["end_frame"].as_i64().unwrap());

    // Pause candidate replay returns same commit; deleting its execution record
    // and replaying repairs it without a new version.
    let (pause_replay, _) = client
        .project_task(&folder, "apply_pause_candidate", Some(pause_input.clone()), false)
        .expect_ok("replay pause candidate");
    assert_eq!(pause_replay["commit"]["replayed"], json!(true));
    assert_eq!(pause_replay["commit"]["revision_id"], json!(v3_id));
    assert_eq!(pause_replay["commit"]["revision_number"], json!(3));
    let natural_record = fixture
        .workspace_dir(&pid)
        .join("speech/natural/executions")
        .join(format!("{v3_id}.json"));
    assert!(natural_record.is_file(), "natural execution record exists");
    fs::remove_file(&natural_record).expect("delete natural execution record");
    let (pause_repair, _) = client
        .project_task(&folder, "apply_pause_candidate", Some(pause_input), false)
        .expect_ok("replay pause candidate repair record");
    assert_eq!(pause_repair["commit"]["replayed"], json!(true));
    assert_eq!(pause_repair["result"]["replayed"], json!(true));
    assert_eq!(pause_repair["result"]["seams_repaired"], json!(true));
    assert!(natural_record.is_file(), "natural execution record repaired");
    assert_eq!(fixture.manifest(&pid)["revisions"].as_array().map(Vec::len), Some(3));

    // 5) Build child index v3 (includes verified pure-pause restore join) and
    // restore only that specified pause; deleted dialogue must stay deleted.
    let (_, _) = client
        .project_task(
            &folder,
            "speech_index_build",
            Some(json!({
                "project_id": pid,
                "expected_revision": "v3",
                "snapshot_id": "idx-v3",
                "language": "zh"
            })),
            false,
        )
        .expect_ok("build index v3");
    let (index_v3, _) = client
        .project_task(
            &folder,
            "speech_index",
            Some(json!({"index_snapshot": "idx-v3", "limit": 20})),
            false,
        )
        .expect_ok("read index v3");
    let joins = index_v3["result"]["joins"].as_array().expect("joins");
    let breath_join = joins
        .iter()
        .find(|join| join["breath_available"] == json!(true))
        .expect("verified pure pause join")
        .clone();
    let join_id = breath_join["id"].as_str().unwrap().to_string();
    assert!(breath_join["left_source"] == breath_join["right_source"]);
    let no_breath_join = joins
        .iter()
        .find(|join| join["breath_available"] == json!(false))
        .expect("deleted-word gap join is not breath available")
        .clone();
    let no_breath_id = no_breath_join["id"].as_str().unwrap().to_string();

    // Restoring a deleted-word join must be refused with zero commit.
    let manifest_guard = fixture.manifest_bytes(&pid);
    let (bad_restore, _) = client
        .project_task(
            &folder,
            "apply_edit",
            Some(speech_edit_input(
                &pid,
                "req-restore-deleted-gap",
                "v3",
                "idx-v3",
                json!([{"op": "restore_pause", "join": no_breath_id, "amount": "one_breath"}]),
            )),
            false,
        )
        .expect_error(&["invalid_request"], "restore deleted-word gap");
    assert!(bad_restore["error"]["details"]["speech_error_code"].is_string());
    assert_eq!(fixture.manifest_bytes(&pid), manifest_guard);

    let (missing_join, _) = client
        .project_task(
            &folder,
            "apply_edit",
            Some(speech_edit_input(
                &pid,
                "req-restore-unknown-join",
                "v3",
                "idx-v3",
                json!([{"op": "restore_pause", "join": "pj999", "amount": "one_breath"}]),
            )),
            false,
        )
        .expect_error(&["invalid_request"], "restore unknown join");
    assert!(missing_join["error"]["details"]["speech_error_code"].is_string());
    assert_eq!(fixture.manifest_bytes(&pid), manifest_guard);

    let restore_input = speech_edit_input(
        &pid,
        "req-restore-pause",
        "v3",
        "idx-v3",
        json!([{"op": "restore_pause", "join": join_id, "amount": "one_breath"}]),
    );
    let (restore, _) = client
        .project_task(&folder, "apply_edit", Some(restore_input.clone()), false)
        .expect_ok("restore specified pause");
    assert_eq!(restore["commit"]["committed"], json!(true));
    assert_eq!(restore["commit"]["revision_number"], json!(4));
    assert_eq!(restore["commit"]["preview_state"], json!("playable"));
    let v4_id = restore["commit"]["revision_id"].as_str().unwrap().to_string();
    let manifest_v4 = fixture.manifest(&pid);
    assert_eq!(manifest_v4["revisions"].as_array().map(Vec::len), Some(4));
    assert_eq!(manifest_v4["revisions"][3]["parent"], json!(v3_id));
    assert_eq!(manifest_v4["revisions"][3]["frames"], json!(280));
    let restore_record = &restore["result"]["join_records"][0];
    assert_eq!(
        restore_record["restored_source_range"],
        pause_seam["removed_source_range"]
    );
    // Deleted words [5,25) remain absent; restored pause [from,to) is present.
    let clips_v4 = manifest_v4["revisions"][3]["clips"].as_array().unwrap();
    let covers = |clips: &[Value], frame: i64| {
        clips.iter().any(|clip| {
            let a = clip["in_frame"].as_i64().unwrap();
            let b = clip["out_frame"].as_i64().unwrap();
            a <= frame && frame < b
        })
    };
    assert!(!covers(clips_v4, 10), "deleted words came back: {clips_v4:?}");
    assert!(covers(clips_v4, removed_source["start_frame"].as_i64().unwrap()));
    assert!(covers(clips_v4, removed_source["end_frame"].as_i64().unwrap() - 1));
    // Captions and effect cue return to v2 positions after restoring the pause.
    assert_eq!(manifest_v4["revisions"][3]["captions"][0], manifest_v2["revisions"][1]["captions"][0]);
    assert_eq!(
        manifest_v4["revisions"][3]["mix"]["cues"][0]["at_ms"],
        manifest_v2["revisions"][1]["mix"]["cues"][0]["at_ms"]
    );
    let (restore_replay, _) = client
        .project_task(&folder, "apply_edit", Some(restore_input), false)
        .expect_ok("replay restore");
    assert_eq!(restore_replay["commit"]["replayed"], json!(true));
    assert_eq!(restore_replay["commit"]["revision_id"], json!(v4_id));
    assert_eq!(fixture.manifest(&pid)["revisions"].as_array().map(Vec::len), Some(4));

    // 6) Read-only seam/risk review + audition references.
    let manifest_before_review = fixture.manifest_bytes(&pid);
    let (review, _) = client
        .project_task(
            &folder,
            "speech_review",
            Some(json!({"version": "v2", "limit": 3, "compact": false})),
            false,
        )
        .expect_ok("speech review v2");
    assert_eq!(review["result"]["schema_version"], json!("cutline.review_seams.v1"));
    assert_eq!(review["result"]["manual_judgment"]["confirmed_by_human"], json!(false));
    assert_eq!(review["result"]["manual_judgment"]["auto_approved"], json!(false));
    assert!(review["result"]["content_fingerprint"].as_str().is_some());
    let ordered = review["result"]["automatic_detection"]["ordered_seam_ids"]
        .as_array()
        .expect("ordered seams");
    assert!(!ordered.is_empty(), "review found seams: {}", review["result"]);
    let seam_id = ordered[0].as_str().unwrap().to_string();
    let (compact_review, _) = client
        .project_task(
            &folder,
            "speech_review",
            Some(json!({"version": "v2", "limit": 3, "compact": true})),
            false,
        )
        .expect_ok("compact speech review");
    assert!(compact_review["result"]
        .as_str()
        .is_some_and(|text| text.contains("content_fingerprint=") && text.contains("auto_approved=false")));
    assert_eq!(fixture.manifest_bytes(&pid), manifest_before_review);

    let (audition, audition_content) = client
        .project_task(
            &folder,
            "speech_audition",
            Some(json!({
                "version": "v2",
                "project_id": pid,
                "seam_id": seam_id,
                "context_ms": 1000,
                "side": "a"
            })),
            false,
        )
        .expect_ok("speech audition");
    assert_eq!(audition["result"]["seam_id"], json!(seam_id));
    assert_eq!(audition["result"]["schema_version"], json!("cutline.seam_audition.v1"));
    assert_eq!(audition["result"]["approval"]["confirmed_by_human"], json!(false));
    assert_eq!(audition["result"]["cache"]["hit"], json!(false));
    assert_eq!(audition["result"]["verified_audio"]["side"], json!("a"));
    let refs = audition["result"]["audio_references"].as_array().unwrap();
    assert_eq!(refs.len(), 2);
    for side in refs {
        let rel = side["workspace_relative_audio"].as_str().unwrap();
        assert!(!rel.starts_with('/'), "must be relative reference: {rel}");
        assert!(fixture.workspace_dir(&pid).join(rel).is_file(), "audition audio missing: {rel}");
        assert!(side["audio_url"].as_str().unwrap().starts_with("/api/projects/"));
    }
    let audition_text = audition_content[0]["text"].as_str().unwrap();
    assert!(!audition_text.contains(&fixture.workspace_dir(&pid).to_string_lossy().to_string()));
    let (audition_hit, _) = client
        .project_task(
            &folder,
            "speech_audition",
            Some(json!({
                "version": "v2",
                "seam_id": seam_id,
                "context_ms": 1000,
                "side": "b",
                "compact": true
            })),
            false,
        )
        .expect_ok("speech audition cache hit compact");
    assert!(audition_hit["result"]
        .as_str()
        .is_some_and(|text| text.contains("hit=true")));
    assert_eq!(fixture.manifest(&pid)["revisions"].as_array().map(Vec::len), Some(4));

    // 7) Image result and pure-text host behavior on fixed v4 via view_frames.
    let (frames, frame_content) = client
        .project_task(
            &folder,
            "view_frames",
            Some(json!({"target": "timeline", "id": v4_id, "frames": [0], "compact": true})),
            false,
        )
        .expect_ok("view frames v4");
    assert_eq!(frames["action"], json!("view_frames"));
    assert!(frame_content.iter().any(|block| block["type"] == json!("image")));
    assert!(frames.get("retrieval_request").is_none());

    // 8) Close MCP process, reopen, verify durable state & preview retry.
    let (status, stderr) = client.close();
    assert!(status.success(), "MCP exit: {stderr}");
    assert!(stderr.is_empty(), "MCP stderr: {stderr}");

    // Simulate a failed/missing preview for the fixed v4 revision while closed.
    let manifest_path = fixture.manifest_path(&pid);
    let mut manifest_value: Value =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest_value["previews"][&v4_id] = json!({
        "state": "failed",
        "error": {"code": "render_failed", "message": "injected preview failure"}
    });
    fs::write(&manifest_path, serde_json::to_vec(&manifest_value).unwrap()).unwrap();
    let preview_path = fixture
        .workspace_dir(&pid)
        .join("revisions")
        .join(&v4_id)
        .join("preview.mp4");
    if preview_path.exists() {
        fs::remove_file(&preview_path).expect("remove preview");
    }

    let mut reopened = McpClient::spawn(&fixture);
    let (reopened_project, _) = reopened
        .project_task(&folder, "open", None, false)
        .expect_ok("reopen after process close");
    assert_eq!(reopened_project["project"]["id"], json!(pid));
    assert_eq!(reopened_project["project"]["version_count"], json!(4));
    assert_eq!(reopened_project["project"]["current_revision"]["id"], json!(v4_id));
    let manifest_before_retry = fixture.manifest_bytes(&pid);
    let (preview_retry, _) = reopened
        .project_task(
            &folder,
            "speech_preview_retry",
            Some(json!({"version": v4_id, "project_id": pid})),
            false,
        )
        .expect_ok("speech preview retry");
    assert_eq!(preview_retry["result"]["new_version"], json!(false));
    assert_eq!(preview_retry["result"]["revision_id"], json!(v4_id));
    assert_eq!(preview_retry["result"]["state"], json!("playable"));
    assert_eq!(preview_retry["result"]["preview_changed"], json!(true));
    assert!(preview_path.is_file(), "preview regenerated");
    let after_retry = fixture.manifest(&pid);
    assert_eq!(after_retry["revisions"].as_array().map(Vec::len), Some(4));
    assert_eq!(after_retry["current"], json!(v4_id));
    assert_ne!(fixture.manifest_bytes(&pid), manifest_before_retry);

    // Replaying the original speech edit on the reopened process still returns
    // the original commit (replayed=true), never a new version.
    let (reopen_replay, _) = reopened
        .project_task(&folder, "apply_edit", Some(s01_input), false)
        .expect_ok("replay original speech edit after reopen");
    assert_eq!(reopen_replay["commit"]["replayed"], json!(true));
    assert_eq!(reopen_replay["commit"]["revision_id"], json!(v2_id));
    assert_eq!(reopen_replay["result"]["version_count"], json!(4));
    let (status, stderr) = reopened.close();
    assert!(status.success(), "reopened MCP exit: {stderr}");
    assert!(stderr.is_empty(), "reopened MCP stderr: {stderr}");
}

fn manifest_bytes_id(fixture: &MediaFixture, project_id: &str) -> Vec<u8> {
    fixture.manifest_bytes(project_id)
}


#[test]
fn speech_async_jobs_and_sync_replay_share_commit_credentials() {
    let fixture = MediaFixture::new();
    let mut client = McpClient::spawn(&fixture);
    let project = create_v1_with_media(&fixture, &mut client);
    let pid = project.project_id.clone();
    let folder = project.folder.clone();

    // Async speech_index_build.
    let reply = client.project_task(
        &folder,
        "speech_index_build",
        Some(json!({
            "project_id": pid,
            "expected_revision": "v1",
            "snapshot_id": "idx-job-v1",
            "language": "zh",
            "compact": true
        })),
        true,
    );
    let (submit, _) = match reply {
        Reply::Tool { is_error: false, payload, content } if payload["ok"] == json!(true) => (payload, content),
        other => panic!("async index_build submit failed: {other:?}"),
    };
    let job_id = submit["job_id"].as_str().expect("job id").to_string();
    let terminal = wait_job(&mut client, &folder, &job_id);
    assert_eq!(terminal["state"], json!("completed"), "index job: {terminal}");
    assert_eq!(terminal["result"]["action"], json!("speech_index_build"));
    assert!(terminal["result"]["result"].as_str().is_some_and(|text| text.contains("idx-job-v1")));

    // Async strict speech apply_edit remove_words.
    let (index_page, _) = client
        .project_task(
            &folder,
            "speech_index",
            Some(json!({"index_snapshot": "idx-job-v1", "limit": 10})),
            false,
        )
        .expect_ok("read idx job v1");
    let sentence = index_page["result"]["sentences"]
        .as_array()
        .unwrap()
        .iter()
        .find(|sentence| sentence["body_text"].as_str().is_some_and(|text| text.contains("这个功能")))
        .expect("second sentence")
        .clone();
    let clip_id = sentence["clip_id"].as_str().unwrap().to_string();
    let words = sentence["words"].as_array().unwrap();
    let first_word = words[0]["word_id"].as_str().unwrap().to_string();
    let last_word = words[1]["word_id"].as_str().unwrap().to_string();
    let edit_input = speech_edit_input(
        &pid,
        "req-job-remove",
        "v1",
        "idx-job-v1",
        json!([{
            "op": "remove_words",
            "clip": clip_id,
            "first": first_word,
            "last_inclusive": last_word
        }]),
    );
    let reply = client.project_task(&folder, "apply_edit", Some(edit_input.clone()), true);
    let (submit, _) = match reply {
        Reply::Tool { is_error: false, payload, content } if payload["ok"] == json!(true) => (payload, content),
        other => panic!("async speech apply_edit submit failed: {other:?}"),
    };
    let job_id = submit["job_id"].as_str().expect("job id").to_string();
    let terminal = wait_job(&mut client, &folder, &job_id);
    assert_eq!(terminal["state"], json!("completed"), "edit job: {terminal}");
    assert_eq!(terminal["result"]["action"], json!("apply_edit"));
    assert_eq!(terminal["result"]["commit"]["committed"], json!(true));
    assert_eq!(terminal["result"]["commit"]["revision_number"], json!(2));
    assert_eq!(terminal["result"]["result"]["kind"], json!("speech_edit"));
    let v2_id = terminal["result"]["commit"]["revision_id"].as_str().unwrap().to_string();
    let manifest_after_job = fixture.manifest_bytes(&pid);
    assert_eq!(fixture.manifest(&pid)["revisions"].as_array().map(Vec::len), Some(2));

    // Sync replay of the async request returns the same commit; no new version.
    let (sync_replay, _) = client
        .project_task(&folder, "apply_edit", Some(edit_input), false)
        .expect_ok("sync replay of async speech edit");
    assert_eq!(sync_replay["commit"]["replayed"], json!(true));
    assert_eq!(sync_replay["commit"]["revision_id"], json!(v2_id));
    assert_eq!(sync_replay["result"]["version_count"], json!(2));
    assert_eq!(fixture.manifest_bytes(&pid), manifest_after_job);

    // Build v2 index sync, analyze async, apply pause candidate async.
    let (_, _) = client
        .project_task(
            &folder,
            "speech_index_build",
            Some(json!({
                "project_id": pid,
                "expected_revision": "v2",
                "snapshot_id": "idx-job-v2",
                "language": "zh"
            })),
            false,
        )
        .expect_ok("build index v2");
    let reply = client.project_task(
        &folder,
        "speech_analyze",
        Some(json!({
            "project_id": pid,
            "expected_revision": "v2",
            "index_snapshot": "idx-job-v2",
            "compact": false
        })),
        true,
    );
    let (submit, _) = match reply {
        Reply::Tool { is_error: false, payload, content } if payload["ok"] == json!(true) => (payload, content),
        other => panic!("async analyze submit failed: {other:?}"),
    };
    let job_id = submit["job_id"].as_str().expect("job id").to_string();
    let terminal = wait_job(&mut client, &folder, &job_id);
    assert_eq!(terminal["state"], json!("completed"), "analyze job: {terminal}");
    assert_eq!(terminal["result"]["action"], json!("speech_analyze"));
    let pauses = terminal["result"]["result"]["adopted_pause_candidates"]
        .as_array()
        .expect("async analyze pauses");
    assert!(!pauses.is_empty(), "async analyze pauses empty: {terminal}");
    let candidate_id = pauses[0]["candidate_id"].as_str().unwrap().to_string();
    let pause_input = json!({
        "project_id": pid,
        "expected_revision": "v2",
        "index_snapshot": "idx-job-v2",
        "request_id": "req-job-pause",
        "candidate_id": candidate_id,
    });
    let reply = client.project_task(&folder, "apply_pause_candidate", Some(pause_input.clone()), true);
    let (submit, _) = match reply {
        Reply::Tool { is_error: false, payload, content } if payload["ok"] == json!(true) => (payload, content),
        other => panic!("async pause candidate submit failed: {other:?}"),
    };
    let job_id = submit["job_id"].as_str().expect("job id").to_string();
    let terminal = wait_job(&mut client, &folder, &job_id);
    assert_eq!(terminal["state"], json!("completed"), "pause job: {terminal}");
    assert_eq!(terminal["result"]["action"], json!("apply_pause_candidate"));
    assert_eq!(terminal["result"]["commit"]["committed"], json!(true));
    assert_eq!(terminal["result"]["commit"]["revision_number"], json!(3));
    let v3_id = terminal["result"]["commit"]["revision_id"].as_str().unwrap().to_string();
    let manifest_after_pause = fixture.manifest_bytes(&pid);
    let (sync_pause_replay, _) = client
        .project_task(&folder, "apply_pause_candidate", Some(pause_input), false)
        .expect_ok("sync replay async pause candidate");
    assert_eq!(sync_pause_replay["commit"]["replayed"], json!(true));
    assert_eq!(sync_pause_replay["commit"]["revision_id"], json!(v3_id));
    assert_eq!(fixture.manifest_bytes(&pid), manifest_after_pause);
    assert_eq!(fixture.manifest(&pid)["revisions"].as_array().map(Vec::len), Some(3));

    // Job cancellation after terminal state is idempotent and keeps state/finished_at.
    let finished_at = terminal["finished_at"].clone();
    let (cancelled, _) = client
        .project_task(
            &folder,
            "job_cancel",
            Some(json!({"job_id": job_id})),
            false,
        )
        .expect_ok("cancel terminal job");
    assert_eq!(cancelled["state"], json!("completed"));
    assert_eq!(cancelled["finished_at"], finished_at);

    let (status, stderr) = client.close();
    assert!(status.success(), "MCP exit: {stderr}");
    assert!(stderr.is_empty(), "MCP stderr: {stderr}");
}

#[test]
fn speech_same_source_two_clips_deletes_only_selected_second_occurrence() {
    let fixture = MediaFixture::new();
    let mut client = McpClient::spawn(&fixture);
    let folder = fixture.folder();
    let (pid, _) = open_project(&mut client, &folder);
    fs::copy(&fixture.source_mp4, fixture.workspace.join("clip.mp4")).expect("copy clip");
    let (_, _) = client
        .project_task(
            &folder,
            "import",
            Some(json!({"kind": "video", "path": "clip.mp4"})),
            false,
        )
        .expect_ok("import source");
    let (_, _) = client
        .project_task(
            &folder,
            "transcribe",
            Some(json!({"target": "source", "id": "a1", "language": "zh"})),
            false,
        )
        .expect_ok("transcribe source");
    // Two timeline instances reuse the same source asset.
    let (v1, _) = client
        .project_task(
            &folder,
            "apply_edit",
            Some(json!({
                "project_id": pid,
                "request_id": "same-source-v1",
                "expected_revision": null,
                "operations": [
                    {"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 300},
                    {"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 300}
                ],
                "proof": "none",
                "compact": true
            })),
            false,
        )
        .expect_ok("create two-instance v1");
    let v1_id = v1["commit"]["revision_id"].as_str().unwrap().to_string();
    assert_eq!(fixture.manifest(&pid)["revisions"][0]["frames"], json!(600));
    assert_eq!(
        fixture.manifest(&pid)["revisions"][0]["clips"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );

    let (_, _) = client
        .project_task(
            &folder,
            "speech_index_build",
            Some(json!({
                "project_id": pid,
                "expected_revision": v1_id,
                "snapshot_id": "idx-2inst",
                "language": "zh"
            })),
            false,
        )
        .expect_ok("build two-instance index");
    let (page, _) = client
        .project_task(
            &folder,
            "speech_index",
            Some(json!({"index_snapshot": "idx-2inst", "limit": 20})),
            false,
        )
        .expect_ok("read two-instance index");
    let sentences: Vec<Value> = page["result"]["sentences"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|sentence| {
            sentence["body_text"]
                .as_str()
                .is_some_and(|text| text.contains("我们今天"))
        })
        .cloned()
        .collect();
    assert_eq!(sentences.len(), 2, "both instances have sentence: {sentences:?}");
    let clip_ids: std::collections::BTreeSet<String> = sentences
        .iter()
        .map(|sentence| sentence["clip_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(clip_ids.len(), 2, "instances have distinct clip IDs");
    let second = sentences
        .iter()
        .max_by_key(|sentence| {
            sentence["source_range"]["start_frame"]
                .as_i64()
                .unwrap_or(i64::MIN)
        })
        .unwrap()
        .clone();
    let first = sentences
        .iter()
        .find(|sentence| sentence["clip_id"] != second["clip_id"])
        .unwrap()
        .clone();
    let second_clip = second["clip_id"].as_str().unwrap().to_string();
    let second_words = second["words"].as_array().unwrap();
    assert_eq!(second_words.len(), 7);
    let first_word = second_words[0]["word_id"].as_str().unwrap().to_string();
    let second_word = second_words[1]["word_id"].as_str().unwrap().to_string();
    let first_word_original_source = second_words[0]["source_range"].clone();
    let first_sentence_source = first["source_range"].clone();

    let (deleted, _) = client
        .project_task(
            &folder,
            "apply_edit",
            Some(speech_edit_input(
                &pid,
                "req-2inst-second-only",
                &v1_id,
                "idx-2inst",
                json!([{
                    "op": "remove_words",
                    "clip": second_clip,
                    "first": first_word,
                    "last_inclusive": second_word
                }]),
            )),
            false,
        )
        .expect_ok("delete only second instance");
    assert_eq!(deleted["commit"]["revision_number"], json!(2));
    let v2_id = deleted["commit"]["revision_id"].as_str().unwrap().to_string();
    let manifest = fixture.manifest(&pid);
    let rev2 = &manifest["revisions"][1];
    assert_eq!(rev2["frames"], json!(580));
    let clips = rev2["clips"].as_array().unwrap();
    assert_eq!(clips.len(), 3);
    // First instance is completely untouched.
    assert_eq!(clips[0]["in_frame"], json!(0));
    assert_eq!(clips[0]["out_frame"], json!(300));
    assert_eq!(clips[0]["start_frame"], json!(0));
    // Second instance is split only inside the selected source range.
    assert_eq!(clips[1]["in_frame"], json!(0));
    assert_eq!(clips[1]["out_frame"], json!(5));
    assert_eq!(clips[2]["in_frame"], json!(25));
    assert_eq!(clips[2]["out_frame"], json!(300));
    // Child index retains first instance sentence/words and original geometry.
    let (_, _) = client
        .project_task(
            &folder,
            "speech_index_build",
            Some(json!({
                "project_id": pid,
                "expected_revision": v2_id,
                "snapshot_id": "idx-2inst-v2",
                "language": "zh"
            })),
            false,
        )
        .expect_ok("build child index two-instance");
    let (child_page, _) = client
        .project_task(
            &folder,
            "speech_index",
            Some(json!({"index_snapshot": "idx-2inst-v2", "limit": 20})),
            false,
        )
        .expect_ok("read child index two-instance");
    let first_after = child_page["result"]["sentences"]
        .as_array()
        .unwrap()
        .iter()
        .find(|sentence| sentence["clip_id"] == first["clip_id"])
        .expect("first instance sentence preserved")
        .clone();
    assert_eq!(first_after["source_range"], first_sentence_source);
    let first_after_words = first_after["words"].as_array().unwrap();
    assert_eq!(first_after_words.len(), 7);
    assert_eq!(first_after_words[0]["source_range"], first_word_original_source);
    assert!(child_page["result"]["sentences"]
        .as_array()
        .unwrap()
        .iter()
        .all(|sentence| sentence["clip_id"] != second["clip_id"]
            || sentence["words"].as_array().is_none_or(|words| words.iter().all(|word| {
                word["source_range"]["start_frame"].as_i64().unwrap_or(0) >= 25
            }))));

    let (status, stderr) = client.close();
    assert!(status.success(), "MCP exit: {stderr}");
    assert!(stderr.is_empty(), "MCP stderr: {stderr}");
}

#[test]
fn speech_errors_silent_source_missing_word_timings_stale_index_and_protocol_parse() {
    let fixture = MediaFixture::new();
    // Video with no audio track.
    let no_audio = fixture.whisper_json.parent().unwrap().join("no-audio.mp4");
    run_ffmpeg(&[
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x90:rate=25:duration=2",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-an",
        no_audio.to_str().unwrap(),
    ]);
    let workspace_a = fixture.whisper_json.parent().unwrap().join("ws-a");
    fs::create_dir_all(&workspace_a).unwrap();
    let folder_a = workspace_a.canonicalize().unwrap().to_str().unwrap().to_string();
    let mut client = McpClient::spawn(&fixture);
    let (pid_a, _) = open_project(&mut client, &folder_a);
    fs::copy(&no_audio, workspace_a.join("silent.mp4")).unwrap();
    let (imported, _) = client
        .project_task(
            &folder_a,
            "import",
            Some(json!({"kind": "video", "path": "silent.mp4"})),
            false,
        )
        .expect_ok("import silent video");
    assert_eq!(imported["result"]["asset"]["has_audio"], json!(false));
    let frames = imported["result"]["asset"]["frames"].as_i64().unwrap();
    let (transcribe_err, _) = client
        .project_task(
            &folder_a,
            "transcribe",
            Some(json!({"target": "source", "id": "a1", "language": "zh"})),
            false,
        )
        .expect_error(&["action_failed"], "silent source transcribe");
    assert_eq!(transcribe_err["error"]["message"], json!("语音转写失败"));
    assert_eq!(
        transcribe_err["error"]["details"]["reason"],
        json!("source_audio_missing")
    );
    let (_, _) = client
        .project_task(
            &folder_a,
            "apply_edit",
            Some(json!({
                "project_id": pid_a,
                "request_id": "no-audio-v1",
                "expected_revision": null,
                "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": frames}],
                "proof": "none",
                "compact": true
            })),
            false,
        )
        .expect_ok("create silent v1");
    let manifest_before = fixture.manifest_bytes(&pid_a);
    let (index_err, _) = client
        .project_task(
            &folder_a,
            "speech_index_build",
            Some(json!({
                "project_id": pid_a,
                "expected_revision": "v1",
                "snapshot_id": "idx-silent",
                "compact": true
            })),
            false,
        )
        .expect_error(&["invalid_snapshot"], "silent source index build");
    assert_eq!(index_err["error"]["details"]["reason"], json!("asset_without_audio"));
    assert_eq!(fixture.manifest_bytes(&pid_a), manifest_before);
    assert!(!fixture.workspace_dir(&pid_a).join("speech/indexes").exists());

    // Now replace the offline transcription output with sentence-only timing
    // (no word timestamps) for a fresh project.
    let original_whisper = fs::read(&fixture.whisper_json).unwrap();
    let no_words = json!({
        "language": "zh",
        "segments": [{
            "start": 0.2,
            "end": 2.4,
            "text": "没有词级时间"
        }]
    });
    fs::write(&fixture.whisper_json, serde_json::to_vec(&no_words).unwrap()).unwrap();
    let workspace_b = fixture.whisper_json.parent().unwrap().join("ws-b");
    fs::create_dir_all(&workspace_b).unwrap();
    let folder_b = workspace_b.canonicalize().unwrap().to_str().unwrap().to_string();
    let (pid_b, _) = open_project(&mut client, &folder_b);
    fs::copy(&fixture.source_mp4, workspace_b.join("clip.mp4")).unwrap();
    let (_, _) = client
        .project_task(
            &folder_b,
            "import",
            Some(json!({"kind": "video", "path": "clip.mp4"})),
            false,
        )
        .expect_ok("import clip b");
    let (transcript_b, _) = client
        .project_task(
            &folder_b,
            "transcribe",
            Some(json!({"target": "source", "id": "a1", "language": "zh"})),
            false,
        )
        .expect_ok("transcribe without word timings");
    assert_eq!(
        transcript_b["result"]["transcript"]["segments"][0]
            .get("words")
            .and_then(Value::as_array)
            .map_or(0, Vec::len),
        0
    );
    let (_, _) = client
        .project_task(
            &folder_b,
            "apply_edit",
            Some(json!({
                "project_id": pid_b,
                "request_id": "no-words-v1",
                "expected_revision": null,
                "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 300}],
                "proof": "none",
                "compact": true
            })),
            false,
        )
        .expect_ok("create no-words v1");
    let (built_b, _) = client
        .project_task(
            &folder_b,
            "speech_index_build",
            Some(json!({
                "project_id": pid_b,
                "expected_revision": "v1",
                "snapshot_id": "idx-no-words",
                "language": "zh"
            })),
            false,
        )
        .expect_ok("build no-words index");
    assert_eq!(built_b["result"]["document"]["degraded_sentences"], json!(1));
    assert_eq!(built_b["result"]["document"]["gap_count"], json!(1));
    let (page_b, _) = client
        .project_task(
            &folder_b,
            "speech_index",
            Some(json!({"index_snapshot": "idx-no-words", "limit": 10})),
            false,
        )
        .expect_ok("read no-words index");
    let sentence = &page_b["result"]["sentences"][0];
    assert_eq!(sentence["degraded"], json!(true));
    assert_eq!(sentence["words"].as_array().map(Vec::len), Some(0));
    assert_eq!(
        page_b["result"]["gaps"][0]["reason"],
        json!("missing_word_timing")
    );
    let (analyze_b, _) = client
        .project_task(
            &folder_b,
            "speech_analyze",
            Some(json!({
                "project_id": pid_b,
                "expected_revision": "v1",
                "index_snapshot": "idx-no-words"
            })),
            false,
        )
        .expect_ok("analyze no-words index");
    assert!(analyze_b["result"]["adopted_word_candidates"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(analyze_b["result"]["evidence_gaps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|gap| gap["reason"] == json!("missing_word_timing")));
    assert_eq!(fixture.manifest(&pid_b)["revisions"].as_array().map(Vec::len), Some(1));

    // Wrong word/clip and missing pause candidate are zero-commit errors.
    let manifest_b = fixture.manifest_bytes(&pid_b);
    let (bad_word, _) = client
        .project_task(
            &folder_b,
            "apply_edit",
            Some(speech_edit_input(
                &pid_b,
                "req-bad-word",
                "v1",
                "idx-no-words",
                json!([{"op": "remove_words", "clip": "c1", "first": "w404", "last_inclusive": "w404"}]),
            )),
            false,
        )
        .expect_error(&["invalid_request", "corrupt_record"], "nonexistent word");
    assert!(bad_word["error"]["details"]["speech_error_code"].is_string());
    assert_eq!(fixture.manifest_bytes(&pid_b), manifest_b);
    let (bad_candidate, _) = client
        .project_task(
            &folder_b,
            "apply_pause_candidate",
            Some(json!({
                "project_id": pid_b,
                "expected_revision": "v1",
                "index_snapshot": "idx-no-words",
                "request_id": "req-bad-candidate",
                "candidate_id": "pc-does-not-exist"
            })),
            false,
        )
        .expect_error(&["invalid_request"], "unknown pause candidate");
    assert_eq!(
        bad_candidate["error"]["details"]["reason"],
        json!("candidate_not_found")
    );
    assert_eq!(fixture.manifest_bytes(&pid_b), manifest_b);
    let (bad_index, _) = client
        .project_task(
            &folder_b,
            "apply_pause_candidate",
            Some(json!({
                "project_id": pid_b,
                "expected_revision": "v1",
                "index_snapshot": "idx-missing",
                "request_id": "req-bad-index",
                "candidate_id": "pc-does-not-exist"
            })),
            false,
        )
        .expect_error(&["unknown_snapshot"], "unknown pause index");
    assert_eq!(bad_index["error"]["details"]["reason"], json!("unknown_snapshot"));
    assert_eq!(fixture.manifest_bytes(&pid_b), manifest_b);

    // Create v2 by ordinary caption edit; the old index must report stale and
    // reject new speech write submissions with zero commit.
    let (_, _) = client
        .project_task(
            &folder_b,
            "apply_edit",
            Some(json!({
                "project_id": pid_b,
                "request_id": "move-current-v2",
                "expected_revision": "v1",
                "operations": [{"op": "remove_range", "start_frame": 290, "end_frame": 300}],
                "caption_ops": [{"op": "add", "start_frame": 1, "end_frame": 2, "text": "字幕"}],
                "proof": "none",
                "compact": true
            })),
            false,
        )
        .expect_ok("ordinary v2");
    assert_eq!(fixture.manifest(&pid_b)["revisions"].as_array().map(Vec::len), Some(2));
    let (stale_read, _) = client
        .project_task(
            &folder_b,
            "speech_index",
            Some(json!({"index_snapshot": "idx-no-words", "limit": 10})),
            false,
        )
        .expect_ok("read stale index remains readable");
    assert_eq!(stale_read["result"]["freshness"]["fresh"], json!(false));
    assert_eq!(stale_read["result"]["freshness"]["state"], json!("stale"));
    assert_eq!(
        stale_read["result"]["freshness"]["reason"],
        json!("revision_not_current")
    );
    let manifest_b2 = fixture.manifest_bytes(&pid_b);
    let (stale_analyze, _) = client
        .project_task(
            &folder_b,
            "speech_analyze",
            Some(json!({
                "project_id": pid_b,
                "expected_revision": "v1",
                "index_snapshot": "idx-no-words"
            })),
            false,
        )
        .expect_error(&["stale_snapshot"], "stale index analyze");
    assert_eq!(
        stale_analyze["error"]["details"]["reason"],
        json!("revision_not_current")
    );
    assert_eq!(fixture.manifest_bytes(&pid_b), manifest_b2);

    // Valid word index on a fresh project: stale fixed parent write is refused.
    fs::write(&fixture.whisper_json, original_whisper).unwrap();
    let workspace_c = fixture.whisper_json.parent().unwrap().join("ws-c");
    fs::create_dir_all(&workspace_c).unwrap();
    let folder_c = workspace_c.canonicalize().unwrap().to_str().unwrap().to_string();
    let (pid_c, _) = open_project(&mut client, &folder_c);
    fs::copy(&fixture.source_mp4, workspace_c.join("clip.mp4")).unwrap();
    let (_, _) = client
        .project_task(
            &folder_c,
            "import",
            Some(json!({"kind": "video", "path": "clip.mp4"})),
            false,
        )
        .expect_ok("import clip c");
    let (_, _) = client
        .project_task(
            &folder_c,
            "transcribe",
            Some(json!({"target": "source", "id": "a1", "language": "zh"})),
            false,
        )
        .expect_ok("transcribe c");
    let (_, _) = client
        .project_task(
            &folder_c,
            "apply_edit",
            Some(json!({
                "project_id": pid_c,
                "request_id": "c-v1",
                "expected_revision": null,
                "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 300}],
                "proof": "none",
                "compact": true
            })),
            false,
        )
        .expect_ok("c v1");
    let (_, _) = client
        .project_task(
            &folder_c,
            "speech_index_build",
            Some(json!({
                "project_id": pid_c,
                "expected_revision": "v1",
                "snapshot_id": "idx-c-v1",
                "language": "zh"
            })),
            false,
        )
        .expect_ok("build c index v1");
    let (page_c, _) = client
        .project_task(
            &folder_c,
            "speech_index",
            Some(json!({"index_snapshot": "idx-c-v1", "limit": 10})),
            false,
        )
        .expect_ok("read c index");
    let sentence_c = &page_c["result"]["sentences"][0];
    let clip_c = sentence_c["clip_id"].as_str().unwrap().to_string();
    let word_c = sentence_c["words"][0]["word_id"].as_str().unwrap().to_string();
    let (_, _) = client
        .project_task(
            &folder_c,
            "apply_edit",
            Some(json!({
                "project_id": pid_c,
                "request_id": "c-to-v2",
                "expected_revision": "v1",
                "operations": [{"op": "remove_range", "start_frame": 290, "end_frame": 300}],
                "proof": "none",
                "compact": true
            })),
            false,
        )
        .expect_ok("advance c current to v2");
    let manifest_c_v2 = fixture.manifest_bytes(&pid_c);
    let (stale_write, _) = client
        .project_task(
            &folder_c,
            "apply_edit",
            Some(speech_edit_input(
                &pid_c,
                "req-stale-write",
                "v1",
                "idx-c-v1",
                json!([{"op": "remove_words", "clip": clip_c, "first": word_c, "last_inclusive": word_c}]),
            )),
            false,
        )
        .expect_error(&["parent_conflict", "stale_revision"], "stale speech write");
    assert!(stale_write["error"]["details"]["reason"].is_string());
    assert_eq!(fixture.manifest_bytes(&pid_c), manifest_c_v2);

    // Protocol layer strictness: unknown fields / missing input / floating version.
    client
        .project_task(
            &folder_b,
            "speech_index_build",
            Some(json!({"expected_revision": "v1", "unknown_field": true})),
            false,
        )
        .expect_rpc_error(-32602, "unknown speech field");
    client
        .project_task(&folder_b, "speech_index_build", None, false)
        .expect_rpc_error(-32602, "missing speech input");
    client
        .project_task(
            &folder_b,
            "speech_review",
            Some(json!({"version": "current"})),
            false,
        )
        .expect_rpc_error(-32602, "floating review version");
    client
        .project_task(
            &folder_b,
            "apply_pause_candidate",
            Some(json!({
                "project_id": pid_b,
                "expected_revision": "v1",
                "index_snapshot": "idx-no-words",
                "request_id": "req-mixed-pause",
                "candidate_id": "pc-1",
                "removed_timeline_range": {"start_frame": 0, "end_frame": 1}
            })),
            false,
        )
        .expect_rpc_error(-32602, "mixed pause candidate field");
    assert_eq!(fixture.manifest_bytes(&pid_b), manifest_b2);
    let (status, stderr) = client.close();
    assert!(status.success(), "MCP exit: {stderr}");
    assert!(stderr.is_empty(), "MCP stderr: {stderr}");
}

struct RealService {
    child: Child,
    stdin: Option<ChildStdin>,
    port: u16,
    stderr_thread: Option<thread::JoinHandle<String>>,
}

impl RealService {
    fn start(fixture: &MediaFixture) -> Self {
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
        command
            .arg("--desktop")
            .env("CUTLINE_DATA", &fixture.data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in fixture.envs() {
            command.env(key, value);
        }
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
        let endpoint = cutline::session::transport::owner::owner_channel_dir(&fixture.data)
            .expect("owner channel dir")
            .join("cutline.sock");
        let started = Instant::now();
        while !endpoint.exists() {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "owner endpoint did not appear"
            );
            thread::sleep(Duration::from_millis(10));
        }
        Self { child, stdin, port, stderr_thread: Some(stderr_thread) }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn stop_graceful(mut self) -> String {
        drop(self.stdin.take());
        let started = Instant::now();
        loop {
            match self.child.try_wait().expect("poll service") {
                Some(status) => {
                    assert!(status.success(), "service exit status: {status:?}");
                    break;
                }
                None if started.elapsed() >= Duration::from_secs(20) => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    panic!("service did not exit gracefully");
                }
                None => thread::sleep(Duration::from_millis(10)),
            }
        }
        self.stderr_thread
            .take()
            .map(|handle| handle.join().unwrap_or_default())
            .unwrap_or_default()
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

fn http_request(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect service http");
    stream.set_read_timeout(Some(Duration::from_secs(20))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(20))).ok();
    let bytes = body
        .map(|value| serde_json::to_vec(value).expect("json body"))
        .unwrap_or_default();
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nX-Cutline-Client: local\r\n"
    );
    if body.is_some() {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", bytes.len()));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).expect("write headers");
    if !bytes.is_empty() {
        stream.write_all(&bytes).expect("write body");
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

fn wait_manifest_revision_count(
    fixture: &MediaFixture,
    project_id: &str,
    expected: usize,
) -> Value {
    let started = Instant::now();
    loop {
        let manifest = fixture.manifest(project_id);
        if manifest["revisions"].as_array().map(Vec::len) == Some(expected) {
            return manifest;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "timed out waiting for {expected} revisions: {manifest}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn r06_owner_routed_speech_flow_desktop_conflict_lock_and_restart_replay() {
    let fixture = MediaFixture::new();
    let service = RealService::start(&fixture);
    let mut mcp_a = McpClient::spawn(&fixture);
    let project = create_v1_with_media(&fixture, &mut mcp_a);
    let pid = project.project_id.clone();
    let folder = project.folder.clone();
    let v1_id = project.v1_id.clone();

    // Owner service identity owns the data-dir Store; MCP routes through it.
    let mut owner = OwnerClient::connect(&fixture.data).expect("connect owner");
    let ping = owner.ping().expect("owner ping");
    assert_eq!(ping.service_pid, service.pid());
    assert_eq!(ping.protocol_version, 1);
    assert_eq!(ping.read_only, true);

    // Second MCP process opens the same project without rescanning media.
    let mut mcp_b = McpClient::spawn(&fixture);
    let (opened_b, _) = mcp_b
        .project_task(&folder, "open", None, false)
        .expect_ok("MCP B open shared project");
    assert_eq!(opened_b["project"]["id"], json!(pid));
    assert_eq!(opened_b["project"]["current_revision"]["id"], json!(v1_id));
    assert_eq!(opened_b["project"]["version_count"], json!(1));
    let (status, desktop_v1, text) =
        http_json(service.port, "GET", &format!("/api/projects/{pid}"), None);
    assert_eq!(status, 200, "desktop GET v1: {text} {desktop_v1}");
    assert_eq!(desktop_v1["current"], json!(v1_id));
    assert_eq!(desktop_v1["revisions"].as_array().map(Vec::len), Some(1));
    assert_eq!(desktop_v1["assets"].as_array().map(Vec::len), Some(1));
    assert_eq!(desktop_v1["sounds"].as_array().map(Vec::len), Some(1));

    // Build v1 index through owner route.
    let (_, _) = mcp_a
        .project_task(
            &folder,
            "speech_index_build",
            Some(json!({
                "project_id": pid,
                "expected_revision": "v1",
                "snapshot_id": "idx-r06-v1",
                "language": "zh"
            })),
            false,
        )
        .expect_ok("build r06 idx v1");
    let (page_v1, _) = mcp_a
        .project_task(
            &folder,
            "speech_index",
            Some(json!({"index_snapshot": "idx-r06-v1", "limit": 10})),
            false,
        )
        .expect_ok("read r06 idx v1");
    let sentence_v1 = &page_v1["result"]["sentences"][0];
    let clip_id = sentence_v1["clip_id"].as_str().unwrap().to_string();
    let delete_first = sentence_v1["words"][0]["word_id"].as_str().unwrap().to_string();
    let delete_last = sentence_v1["words"][1]["word_id"].as_str().unwrap().to_string();

    // Desktop manual caption edit advances current to v2.
    let captions = desktop_v1["revisions"][0]["captions"].clone();
    assert_eq!(captions[0]["text"], json!("开场字幕"));
    let mut edited_captions = captions.as_array().cloned().unwrap();
    edited_captions[0]["text"] = json!("桌面人工改字");
    let (status, edit_body, text) = http_json(
        service.port,
        "POST",
        &format!("/api/projects/{pid}/edits"),
        Some(&json!({
            "expected_revision": v1_id,
            "action": "captions",
            "captions": edited_captions,
        })),
    );
    assert_eq!(status, 202, "desktop caption edit failed: {text} {edit_body}");
    let manifest_v2 = wait_manifest_revision_count(&fixture, &pid, 2);
    let v2_id = manifest_v2["revisions"][1]["id"].as_str().unwrap().to_string();
    assert_eq!(manifest_v2["current"], json!(v2_id));
    assert_eq!(manifest_v2["revisions"][1]["parent"], json!(v1_id));
    assert_eq!(
        manifest_v2["revisions"][1]["captions"][0]["text"],
        json!("桌面人工改字")
    );

    // MCP speech write against stale v1 parent fails with zero commit.
    let manifest_before_stale = fixture.manifest_bytes(&pid);
    let (stale, _) = mcp_a
        .project_task(
            &folder,
            "apply_edit",
            Some(speech_edit_input(
                &pid,
                "r06-old-parent",
                "v1",
                "idx-r06-v1",
                json!([{
                    "op": "remove_words",
                    "clip": clip_id,
                    "first": delete_first,
                    "last_inclusive": delete_last
                }]),
            )),
            false,
        )
        .expect_error(&["parent_conflict", "stale_revision"], "r06 stale parent speech");
    assert!(stale["error"]["details"]["reason"].is_string());
    assert_eq!(fixture.manifest_bytes(&pid), manifest_before_stale);
    assert_eq!(fixture.manifest(&pid)["revisions"].as_array().map(Vec::len), Some(2));

    // Refresh to v2 through owner, rebuild index, and commit speech v3.
    let (refreshed, _) = mcp_a
        .project_task(&folder, "open", None, false)
        .expect_ok("refresh r06 project");
    assert_eq!(refreshed["project"]["current_revision"]["id"], json!(v2_id));
    let (_, _) = mcp_a
        .project_task(
            &folder,
            "speech_index_build",
            Some(json!({
                "project_id": pid,
                "expected_revision": "v2",
                "snapshot_id": "idx-r06-v2",
                "language": "zh"
            })),
            false,
        )
        .expect_ok("build r06 idx v2");
    let (page_v2, _) = mcp_a
        .project_task(
            &folder,
            "speech_index",
            Some(json!({"index_snapshot": "idx-r06-v2", "limit": 10})),
            false,
        )
        .expect_ok("read r06 idx v2");
    assert_eq!(page_v2["result"]["freshness"]["fresh"], json!(true));
    let sentence_v2 = page_v2["result"]["sentences"]
        .as_array()
        .unwrap()
        .iter()
        .find(|sentence| sentence["body_text"].as_str().is_some_and(|text| text.contains("结束语")))
        .expect("r06 final sentence")
        .clone();
    let clip_id = sentence_v2["clip_id"].as_str().unwrap().to_string();
    let first_word = sentence_v2["words"][1]["word_id"].as_str().unwrap().to_string();
    let last_word = first_word.clone();
    let speech_v3_input = speech_edit_input(
        &pid,
        "r06-speech-v3",
        "v2",
        "idx-r06-v2",
        json!([{
            "op": "remove_words",
            "clip": clip_id,
            "first": first_word,
            "last_inclusive": last_word
        }]),
    );
    let (speech_v3, _) = mcp_a
        .project_task(&folder, "apply_edit", Some(speech_v3_input.clone()), false)
        .expect_ok("r06 speech v3 through owner");
    assert_eq!(speech_v3["commit"]["committed"], json!(true));
    assert_eq!(speech_v3["commit"]["replayed"], json!(false));
    assert_eq!(speech_v3["commit"]["revision_number"], json!(3));
    assert_eq!(speech_v3["commit"]["preview_state"], json!("playable"));
    let v3_id = speech_v3["commit"]["revision_id"].as_str().unwrap().to_string();
    let manifest_v3 = wait_manifest_revision_count(&fixture, &pid, 3);
    assert_eq!(manifest_v3["current"], json!(v3_id));
    assert_eq!(manifest_v3["revisions"][2]["parent"], json!(v2_id));
    assert_eq!(manifest_v3["revisions"][2]["frames"], json!(270));
    assert_eq!(
        manifest_v3["revisions"][2]["captions"][0]["text"],
        json!("桌面人工改字")
    );
    let (status, desktop_v3, text) =
        http_json(service.port, "GET", &format!("/api/projects/{pid}"), None);
    assert_eq!(status, 200, "desktop GET v3: {text}");
    assert_eq!(desktop_v3["current"], json!(v3_id));
    assert_eq!(
        desktop_v3["revisions"][2]["captions"][0]["text"],
        json!("桌面人工改字")
    );

    // Desktop HTTP locks a word timeline range on v3; MCP speech remove must
    // fail with locked_region and zero version/protection/manifest writes.
    let (_, _) = mcp_a
        .project_task(
            &folder,
            "speech_index_build",
            Some(json!({
                "project_id": pid,
                "expected_revision": v3_id,
                "snapshot_id": "idx-r06-v3",
                "language": "zh"
            })),
            false,
        )
        .expect_ok("build r06 idx v3");
    let (page_v3, _) = mcp_a
        .project_task(
            &folder,
            "speech_index",
            Some(json!({"index_snapshot": "idx-r06-v3", "limit": 20})),
            false,
        )
        .expect_ok("read r06 idx v3");
    let lock_word = page_v3["result"]["sentences"]
        .as_array()
        .unwrap()
        .iter()
        .find(|sentence| {
            sentence["body_text"]
                .as_str()
                .is_some_and(|text| text.contains("我们今天"))
        })
        .and_then(|sentence| {
            let clip = sentence["clip_id"].as_str()?.to_string();
            sentence["words"].as_array().and_then(|words| {
                words.first().map(|word| {
                    (
                        clip.clone(),
                        word["word_id"].as_str().unwrap().to_string(),
                        word["timeline_range"]["start_frame"].as_i64().unwrap(),
                        word["timeline_range"]["end_frame"].as_i64().unwrap(),
                    )
                })
            })
        })
        .expect("lock target word");
    let (lock_clip, lock_word_id, lock_start, lock_end) = lock_word;
    let manifest_before_lock = fixture.manifest_bytes(&pid);
    let (status, lock_body, text) = http_json(
        service.port,
        "POST",
        &format!("/api/projects/{pid}/protections/locks"),
        Some(&json!({
            "project_id": pid,
            "expected_revision": v3_id,
            "request_id": "r06-lock-1",
            "object": {
                "kind": "timeline_range",
                "start_frame": lock_start,
                "end_frame": lock_end
            }
        })),
    );
    assert_eq!(status, 201, "desktop lock failed: {text} {lock_body}");
    assert!(lock_body["lock_id"].as_str().is_some());
    let protection_file = fixture.workspace_dir(&pid).join("protections.json");
    let protection_before = fs::read(&protection_file).expect("protection bytes");
    let manifest_before_locked_speech = fixture.manifest_bytes(&pid);
    let (locked_error, _) = mcp_a
        .project_task(
            &folder,
            "apply_edit",
            Some(speech_edit_input(
                &pid,
                "r06-locked-speech",
                v3_id.as_str(),
                "idx-r06-v3",
                json!([{
                    "op": "remove_words",
                    "clip": lock_clip,
                    "first": lock_word_id,
                    "last_inclusive": lock_word_id
                }]),
            )),
            false,
        )
        .expect_error(&["locked_region"], "r06 locked speech edit");
    assert_eq!(locked_error["error"]["code"], json!("locked_region"));
    assert_eq!(fixture.manifest_bytes(&pid), manifest_before_locked_speech);
    assert_eq!(fixture.manifest_bytes(&pid), manifest_before_lock);
    assert_eq!(fs::read(&protection_file).unwrap(), protection_before);
    assert_eq!(fixture.manifest(&pid)["revisions"].as_array().map(Vec::len), Some(3));

    // Replay on another MCP process while the same owner holds the Store.
    let manifest_after_v3 = fixture.manifest_bytes(&pid);
    let (replay_b, _) = mcp_b
        .project_task(&folder, "apply_edit", Some(speech_v3_input.clone()), false)
        .expect_ok("r06 replay via MCP B");
    assert_eq!(replay_b["commit"]["replayed"], json!(true));
    assert_eq!(replay_b["commit"]["revision_id"], json!(v3_id));
    assert_eq!(fixture.manifest_bytes(&pid), manifest_after_v3);

    // Stop owner service gracefully, restart it on the same data dir, reopen a
    // fresh MCP process, and replay the same speech request id.
    let (status_a, stderr_a) = mcp_a.close();
    assert!(status_a.success(), "MCP A exit: {stderr_a}");
    assert!(stderr_a.is_empty(), "MCP A stderr: {stderr_a}");
    let (status_b, stderr_b) = mcp_b.close();
    assert!(status_b.success(), "MCP B exit: {stderr_b}");
    assert!(stderr_b.is_empty(), "MCP B stderr: {stderr_b}");
    let service_stderr = service.stop_graceful();
    assert!(!service_stderr.contains("panic"), "service stderr: {service_stderr}");

    let restarted = RealService::start(&fixture);
    let mut mcp_c = McpClient::spawn(&fixture);
    let (opened_c, _) = mcp_c
        .project_task(&folder, "open", None, false)
        .expect_ok("MCP C open after owner restart");
    assert_eq!(opened_c["project"]["id"], json!(pid));
    assert_eq!(opened_c["project"]["current_revision"]["id"], json!(v3_id));
    assert_eq!(opened_c["project"]["version_count"], json!(3));
    let (replay_c, _) = mcp_c
        .project_task(&folder, "apply_edit", Some(speech_v3_input), false)
        .expect_ok("r06 replay after owner restart");
    assert_eq!(replay_c["commit"]["replayed"], json!(true));
    assert_eq!(replay_c["commit"]["revision_id"], json!(v3_id));
    assert_eq!(replay_c["commit"]["revision_number"], json!(3));
    assert_eq!(fixture.manifest(&pid)["revisions"].as_array().map(Vec::len), Some(3));
    assert_eq!(fixture.manifest_bytes(&pid), manifest_after_v3);
    let (status, desktop_final, text) =
        http_json(restarted.port, "GET", &format!("/api/projects/{pid}"), None);
    assert_eq!(status, 200, "desktop GET after restart: {text}");
    assert_eq!(desktop_final["current"], json!(v3_id));
    assert_eq!(desktop_final["revisions"].as_array().map(Vec::len), Some(3));
    let (status_c, stderr_c) = mcp_c.close();
    assert!(status_c.success(), "MCP C exit: {stderr_c}");
    assert!(stderr_c.is_empty(), "MCP C stderr: {stderr_c}");
    let restarted_stderr = restarted.stop_graceful();
    assert!(!restarted_stderr.contains("panic"), "restarted service stderr: {restarted_stderr}");
}
