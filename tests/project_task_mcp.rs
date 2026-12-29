//! End-to-end restricted `project_task` workflow over real stdio MCP.
//!
//! Covers workspace-confined import, frame image content, edit/preview,
//! workspace-confined export, async job dispatch/status and escape rejection
//! without Pi tokens, shell tools or host filesystem access.

use std::{
    io::{BufRead as _, BufReader, Read as _, Write as _},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use serde_json::{Value, json};

struct Client {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
    threads: Vec<thread::JoinHandle<String>>,
}

impl Client {
    fn spawn(data: &Path) -> Self {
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
            .args(["mcp", "serve", "--data"])
            .arg(data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn cutline mcp serve");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let stderr = child.stderr.take().expect("stderr");
        let (tx, lines) = mpsc::channel();
        let out = thread::spawn(move || {
            let mut collected = String::new();
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end_matches(['\n', '\r']).to_string();
                        collected.push_str(&trimmed);
                        collected.push('\n');
                        let _ = tx.send(trimmed);
                    }
                }
            }
            collected
        });
        let err = thread::spawn(move || {
            let mut reader = stderr;
            let mut text = String::new();
            let _ = reader.read_to_string(&mut text);
            text
        });
        Self { child, stdin, lines, threads: vec![out, err] }
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.stdin, "{message}").expect("write request");
        self.stdin.flush().expect("flush");
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(90))
            .expect("timed out waiting for MCP response");
        serde_json::from_str(&line).expect("stdout must be JSON")
    }

    fn initialize(&mut self) {
        let response = self.request(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}),
        );
        assert_eq!(response["result"]["serverInfo"]["name"], "cutline");
    }

    fn tool(&mut self, id: u64, name: &str, arguments: Value) -> (bool, Value, Value) {
        let response = self.request(id, "tools/call", json!({"name": name, "arguments": arguments}));
        let result = response["result"].clone();
        let is_error = result["isError"].as_bool().expect("isError");
        let content = result["content"].clone();
        let first_text = content[0]["text"].as_str().expect("first content block text");
        let payload: Value = serde_json::from_str(first_text).expect("tool text JSON");
        (is_error, payload, content)
    }

    fn finish(mut self) {
        drop(self.stdin);
        let status = self.child.wait().expect("wait child");
        let out = self.threads.remove(0).join().expect("stdout thread");
        let err = self.threads.remove(0).join().expect("stderr thread");
        assert!(status.success(), "server failed: {status:?}; stderr={err}");
        assert!(err.is_empty(), "default stderr must stay quiet: {err}");
        assert!(!out.trim().is_empty());
    }
}

fn make_clip(path: &Path) {
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=25:duration=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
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
    assert!(status.success(), "ffmpeg failed to create test clip");
}

#[test]
fn project_task_runs_no_shell_workflow_with_workspace_confined_paths() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(workspace.join("media")).expect("workspace");
    let data = temp.path().join("data");
    let clip = workspace.join("media/clip.mp4");
    make_clip(&clip);
    let canonical_workspace = workspace.canonicalize().expect("canonical workspace");
    let folder = canonical_workspace.to_str().expect("utf8 folder").to_string();

    let mut client = Client::spawn(&data);
    client.initialize();

    // open creates an empty project before media is added.
    let remove_note = workspace.join("note.txt");
    std::fs::write(&remove_note, "keep").expect("write note");
    std::fs::remove_file(&remove_note).expect("remove note before open");

    // Import the clip via project_task (path is workspace-relative).
    // project_open first binds and syncs the currently-empty workspace.
    let workspace_without_clip = temp.path().join("empty-ws");
    std::fs::create_dir_all(&workspace_without_clip).expect("empty ws");
    let empty_folder = workspace_without_clip.canonicalize().unwrap().to_str().unwrap().to_string();
    let (is_error, opened, _) = client.tool(2, "project_task", json!({"folder": empty_folder, "action": "open"}));
    assert!(!is_error, "open failed: {opened}");
    assert_eq!(opened["result"]["created"], true);

    // Copy clip after open so import action is exercised explicitly.
    std::fs::copy(&clip, workspace_without_clip.join("clip.mp4")).expect("copy clip into workspace");
    let (is_error, imported, _) = client.tool(
        3,
        "project_task",
        json!({
            "folder": empty_folder,
            "action": "import",
            "input": {"kind": "video", "path": "clip.mp4", "name": "测试素材"}
        }),
    );
    assert!(!is_error, "import failed: {imported}");
    assert_eq!(imported["result"]["kind"], "video");
    assert_eq!(imported["result"]["alias"], "a1");

    // View a single frame: MCP response must carry a real image content block.
    let (is_error, viewed, content) = client.tool(
        4,
        "project_task",
        json!({
            "folder": empty_folder,
            "action": "view_frames",
            "input": {"target": "source", "id": "a1", "frames": [0]}
        }),
    );
    assert!(!is_error, "view_frames failed: {viewed}");
    assert_eq!(viewed["action"], "view_frames");
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["mimeType"], "image/jpeg");
    assert!(content[1]["data"].as_str().is_some_and(|data| data.len() > 100));

    // Apply a real multi-track edit (append clip, add caption) and render preview.
    let (is_error, edited, _) = client.tool(
        5,
        "project_task",
        json!({
            "folder": empty_folder,
            "action": "apply_edit",
            "input": {
                "expected_revision": null,
                "operations": [
                    {"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 12}
                ],
                "captions": [
                    {"start_frame": 0, "end_frame": 10, "text": "测试字幕"}
                ],
                "proof": "none",
                "compact": true
            }
        }),
    );
    assert!(!is_error, "apply_edit failed: {edited}");
    assert_eq!(edited["action"], "apply_edit");
    assert_eq!(edited["project"]["current_revision"]["number"], 1);

    // Preview action returns the rendered MP4 path inside the project data dir.
    let (is_error, preview, _) = client.tool(
        6,
        "project_task",
        json!({"folder": empty_folder, "action": "preview", "input": {"version": "v1"}}),
    );
    assert!(!is_error, "preview failed: {preview}");
    let preview_path = PathBuf::from(preview["result"]["video_path"].as_str().unwrap());
    assert!(preview_path.is_file(), "preview file must exist");

    // Export FCPXML asynchronously inside the workspace and poll via project_task job_status.
    let (is_error, job, _) = client.tool(
        7,
        "project_task",
        json!({
            "folder": empty_folder,
            "action": "export",
            "job": true,
            "input": {"format": "fcpxml", "version": "v1", "path": "out/timeline.fcpxml"}
        }),
    );
    assert!(!is_error, "async export submission failed: {job}");
    let job_id = job["job_id"].as_str().expect("job id").to_string();
    let status = loop {
        let (is_error, status, _) = client.tool(
            8,
            "project_task",
            json!({"folder": empty_folder, "action": "job_status", "input": {"job_id": job_id}}),
        );
        assert!(!is_error, "job_status failed: {status}");
        if matches!(status["state"].as_str(), Some("completed" | "failed" | "cancelled")) {
            break status;
        }
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status["state"], "completed", "export job failed: {status}");
    let exported = &status["result"]["result"];
    assert_eq!(exported["format"], "fcpxml");
    assert_eq!(exported["relative_path"], "out/timeline.fcpxml");
    let exported_path = canonical_workspace.parent().unwrap().join("empty-ws/out/timeline.fcpxml");
    assert!(exported_path.is_file(), "export file missing: {}", exported_path.display());
    let xml = std::fs::read_to_string(&exported_path).expect("read export");
    assert!(xml.contains("<fcpxml"), "expected FCPXML output");

    // Export SRT synchronously: second formal export requires overwrite=true or a new path.
    let (is_error, srt, _) = client.tool(
        9,
        "project_task",
        json!({
            "folder": empty_folder,
            "action": "export",
            "input": {"format": "srt", "version": "v1", "path": "out/timeline.srt"}
        }),
    );
    assert!(!is_error, "srt export failed: {srt}");
    assert!(std::fs::read_to_string(workspace_without_clip.join("out/timeline.srt"))
        .unwrap()
        .contains("测试字幕"));

    // Export MP4 copies the rendered preview into the workspace.
    let (is_error, mp4, _) = client.tool(
        10,
        "project_task",
        json!({
            "folder": empty_folder,
            "action": "export",
            "input": {"format": "mp4", "version": "v1", "path": "out/final.mp4"}
        }),
    );
    assert!(!is_error, "mp4 export failed: {mp4}");
    assert!(workspace_without_clip.join("out/final.mp4").is_file());

    // Existing targets are refused unless overwrite=true.
    let (is_error, exists, _) = client.tool(
        11,
        "project_task",
        json!({
            "folder": empty_folder,
            "action": "export",
            "input": {"format": "srt", "version": "v1", "path": "out/timeline.srt"}
        }),
    );
    assert!(is_error);
    assert_eq!(exists["error"]["code"], "output_exists");
    let (is_error, overwritten, _) = client.tool(
        12,
        "project_task",
        json!({
            "folder": empty_folder,
            "action": "export",
            "input": {"format": "srt", "version": "v1", "path": "out/timeline.srt", "overwrite": true}
        }),
    );
    assert!(!is_error, "overwrite export failed: {overwritten}");

    // Path escape attempts (relative .. and absolute outside workspace) are rejected.
    for (index, bad_path) in [
        "../escape.srt".to_string(),
        "/tmp/cutline-escape.srt".to_string(),
        "out/../../escape.srt".to_string(),
    ]
    .into_iter()
    .enumerate()
    {
        let (is_error, rejected, _) = client.tool(
            20 + index as u64,
            "project_task",
            json!({
                "folder": empty_folder,
                "action": "export",
                "input": {"format": "srt", "version": "v1", "path": bad_path}
            }),
        );
        assert!(is_error, "escape path should fail: {bad_path}");
        assert_eq!(rejected["error"]["code"], "unauthorized_path");
    }
    let (is_error, rejected, _) = client.tool(
        30,
        "project_task",
        json!({
            "folder": empty_folder,
            "action": "import",
            "input": {"kind": "video", "path": "../outside.mp4"}
        }),
    );
    assert!(is_error);
    assert_eq!(rejected["error"]["code"], "unauthorized_path");

    // No shell/file tool names are ever exposed.
    let list = client.request(40, "tools/list", json!({}));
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
        ]
    );
    assert!(!names.iter().any(|name| matches!(*name, "bash" | "shell" | "read" | "write" | "edit")));

    client.finish();
    // Suppress unused warnings for helper paths kept for readability.
    let _ = (&canonical_workspace, &folder, &clip);
}
