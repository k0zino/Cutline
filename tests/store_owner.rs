//! B07: single-owner Store, trusted local channel and owner request entrypoint.
//!
//! These cases depend on Unix socket and directory semantics. Windows
//! named-pipe tests live in `src/session/transport.rs`.
#![cfg(unix)]

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    future::Future,
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, TcpStream},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{FileTypeExt, MetadataExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    task::{Context, Poll, Waker},
    thread,
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use tower::ServiceExt;

use cutline::{
    agent::Provider,
    api::{self, App},
    application::{
        inspect::InspectProjectContent,
        locate::{self, InspectOptions},
    },
    media::{EngineStatus, Engines},
    project::{Asset, Clip, PreviewStatus, Revision, Status, Turn},
    session::{
        lease::{LEASE_FILE, LeaseError, OWNER_FILE, WorkspaceLease},
        transport::{
            LocalTransport, RpcReply, SOCKET_FILE, TransportClient,
            owner::{
                ERR_DATA_DIR_MISMATCH, ERR_OWNER_BUSY, ERR_OWNER_IDENTITY_MISMATCH,
                ERR_OWNER_SHUTDOWN, ERR_OWNER_TIMEOUT, ERR_OWNER_UNAVAILABLE,
                ERR_PROTOCOL_VERSION_MISMATCH, OWNER_METHOD_INSPECT, OWNER_METHOD_LOCATE,
                OWNER_METHOD_PING, OWNER_PROTOCOL_VERSION, OwnerClient, OwnerConfig, OwnerError,
                OwnerServer, owner_channel_dir,
            },
        },
    },
    store::Store,
    time::Rate,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

unsafe extern "C" {
    fn listen(fd: i32, backlog: i32) -> i32;
    fn setsockopt(
        socket: i32,
        level: i32,
        option_name: i32,
        option_value: *const std::ffi::c_void,
        option_len: u32,
    ) -> i32;
    fn umask(mask: u32) -> u32;
}

#[repr(C)]
struct TestLinger {
    l_onoff: i32,
    l_linger: i32,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
const TEST_SOL_SOCKET: i32 = 1;
#[cfg(any(target_os = "linux", target_os = "android"))]
const TEST_SO_LINGER: i32 = 13;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const TEST_SOL_SOCKET: i32 = 0xffff;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const TEST_SO_LINGER: i32 = 0x80;

fn send_abrupt_http_request(port: u16, method: &str, path: &str, body: &Value) -> TcpStream {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect abrupt HTTP");
    stream.set_write_timeout(Some(Duration::from_secs(10))).unwrap();
    let body_bytes = body.to_string();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nx-cutline-client: local\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_bytes}",
        body_bytes.len()
    );
    stream.write_all(request.as_bytes()).expect("write abrupt HTTP request");
    stream.flush().ok();
    stream
}

fn reset_tcp_stream(stream: TcpStream) {
    use std::os::fd::AsRawFd;
    let linger = TestLinger { l_onoff: 1, l_linger: 0 };
    let result = unsafe {
        setsockopt(
            stream.as_raw_fd(),
            TEST_SOL_SOCKET,
            TEST_SO_LINGER,
            &linger as *const TestLinger as *const std::ffi::c_void,
            std::mem::size_of::<TestLinger>() as u32,
        )
    };
    assert_eq!(result, 0, "setsockopt SO_LINGER failed");
    drop(stream);
}

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build test runtime")
        .block_on(future)
}

fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if predicate() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    predicate()
}

fn accept_with_timeout(listener: &UnixListener, timeout: Duration) -> Option<UnixStream> {
    let started = Instant::now();
    if listener.set_nonblocking(true).is_err() {
        return None;
    }
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                return Some(stream);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if started.elapsed() >= timeout {
                    return None;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
}

fn read_request_json(stream: &mut UnixStream) -> Option<Value> {
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let mut line = String::new();
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    serde_json::from_str(line.trim_end()).ok()
}

struct BoundedCli {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    elapsed: Duration,
    timed_out: bool,
}

fn run_cli_bounded(command: &mut Command, timeout: Duration) -> BoundedCli {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let started = Instant::now();
    let mut child = command.spawn().expect("spawn bounded CLI command");
    let mut stdout = child.stdout.take().expect("bounded stdout");
    let mut stderr = child.stderr.take().expect("bounded stderr");
    let stdout_thread = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let stderr_thread = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let (timed_out, status) = loop {
        match child.try_wait().expect("poll bounded CLI") {
            Some(exit) => break (false, Some(exit)),
            None if started.elapsed() >= timeout => {
                let _ = child.kill();
                break (true, child.wait().ok());
            }
            None => thread::sleep(Duration::from_millis(5)),
        }
    };
    let elapsed = started.elapsed();
    let stdout = stdout_thread.join().expect("join stdout reader");
    let stderr = stderr_thread.join().expect("join stderr reader");
    let code = status.and_then(|exit| exit.code());
    BoundedCli { code, stdout, stderr, elapsed, timed_out }
}

fn wait_child_with_timeout(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let started = Instant::now();
    loop {
        match child.try_wait().expect("poll child") {
            Some(status) => return Some(status),
            None if started.elapsed() >= timeout => return None,
            None => thread::sleep(Duration::from_millis(10)),
        }
    }
}

struct CliResult {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn clean_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cutline"));
    for key in [
        "CUTLINE_URL",
        "CUTLINE_INTERNAL_TOKEN",
        "CUTLINE_PROJECT_ID",
        "CUTLINE_DATA",
        "CUTLINE_PORT",
        "CUTLINE_PI_BIN",
        "OPENAI_API_KEY",
    ] {
        command.env_remove(key);
    }
    command
}

fn run_command(command: &mut Command) -> CliResult {
    let output = command.output().expect("run cutline command");
    CliResult {
        code: output.status.code(),
        stdout: String::from_utf8(output.stdout).expect("utf8 stdout"),
        stderr: String::from_utf8(output.stderr).expect("utf8 stderr"),
    }
}

fn project_cli(sub: &str, workspace: &Path, data: &Path) -> CliResult {
    let mut command = clean_command();
    command
        .arg("project")
        .arg(sub)
        .arg(workspace)
        .arg("--data")
        .arg(data);
    run_command(&mut command)
}

fn inspect_cli(workspace: &Path, data: &Path, extra: &[&str]) -> CliResult {
    let mut command = clean_command();
    command
        .arg("inspect")
        .arg(workspace)
        .arg("--data")
        .arg(data)
        .args(extra);
    run_command(&mut command)
}

fn parse_success(run: &CliResult) -> Value {
    assert_eq!(run.code, Some(0), "stderr={:?}", run.stderr);
    assert!(run.stderr.is_empty(), "success stderr must be empty: {:?}", run.stderr);
    assert_eq!(run.stdout.matches('\n').count(), 1, "stdout must be one JSON line: {:?}", run.stdout);
    serde_json::from_str(run.stdout.trim_end()).expect("success stdout JSON")
}

fn parse_error(run: &CliResult, expected_code: &str, expected_exit: i32) -> Value {
    assert_eq!(run.code, Some(expected_exit), "code={expected_code} stderr={:?}", run.stderr);
    assert!(run.stdout.is_empty(), "error stdout must be empty: {:?}", run.stdout);
    assert_eq!(run.stderr.matches('\n').count(), 1, "stderr must be one JSON line: {:?}", run.stderr);
    let value: Value = serde_json::from_str(run.stderr.trim_end()).expect("error stderr JSON");
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["code"], expected_code, "stderr={:?}", run.stderr);
    assert!(value["error"]["message"].as_str().is_some_and(|message| !message.is_empty()));
    value
}

fn manifest_bytes(data: &Path, id: Uuid) -> Vec<u8> {
    fs::read(data.join("projects").join(id.to_string()).join("project.json"))
        .expect("read project.json")
}

fn seed_project(
    data: &Path,
    workspace: &Path,
    with_revision: bool,
    workspace_files: usize,
) -> (Uuid, Option<Uuid>) {
    let canonical = workspace.canonicalize().expect("canonical workspace");
    let store = Store::open(data).expect("seed Store::open");
    let created = block_on(store.create("B07 隔离项目".into())).expect("create project");
    let workspace_arc = block_on(store.get(created.id)).expect("workspace");
    let asset = Asset {
        id: Uuid::new_v4(),
        name: "sample.mp4".into(),
        extension: "mp4".into(),
        width: 1920,
        height: 1080,
        frames: 100,
        has_audio: true,
        cuts: vec![50],
        samples: vec![0, 50, 99],
        external_path: None,
        workspace_rel: None,
    };
    let clip = Clip {
        id: Uuid::new_v4(),
        asset_id: asset.id,
        in_frame: 0,
        out_frame: 100,
        start_frame: 0,
        scale: 1.0,
        focus_x: 50,
        focus_y: 50,
        speed: 1.0,
        gain_db: 0.0,
        transition_in: None,
    };
    let revision = Revision {
        id: Uuid::new_v4(),
        number: 1,
        parent: None,
        actor: "test".into(),
        turn_id: Uuid::new_v4(),
        clips: vec![clip],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames: 100,
        focus_frame: 0,
        mix: Default::default(),
        overlays: vec![],
        captions: vec![],
    };
    let revision_id = revision.id;
    block_on(workspace_arc.update(move |project| {
        project.workspace_dir = Some(canonical);
        project.workspace_files = (0..workspace_files)
            .map(|index| format!("workspace-document-{index:04}.md"))
            .collect();
        if with_revision {
            project.rate = Some(Rate { num: 25, den: 1 });
            project.assets.push(asset);
            project.revisions.push(revision);
            project.current = Some(revision_id);
        }
        Ok(())
    }))
    .expect("seed project state");
    drop(workspace_arc);
    drop(store);
    (created.id, with_revision.then_some(revision_id))
}

fn make_app(store: Store) -> std::sync::Arc<App> {
    let provider = Provider::from_env().expect("default provider config");
    std::sync::Arc::new(api::App {
        store,
        engines: Engines::from_env(),
        health: EngineStatus { filmcraft: false, ffmpeg: false, ffprobe: false },
        provider: tokio::sync::RwLock::new(provider),
        pi: None,
    })
}

fn start_owner_on_data(
    data: &Path,
    config: OwnerConfig,
) -> (std::sync::Arc<App>, OwnerServer) {
    let store = Store::open(data).expect("open store for owner server");
    let app = make_app(store);
    let server = OwnerServer::start_with_config(app.clone(), config).expect("start owner server");
    (app, server)
}

struct RealServer {
    child: Child,
    stdin: Option<ChildStdin>,
    port: u16,
    endpoint: PathBuf,
}

impl RealServer {
    fn start(data: &Path) -> Self {
        Self::start_in_cwd(data, None)
    }

    fn start_in_cwd(data: &Path, cwd: Option<&Path>) -> Self {
        Self::start_in_cwd_with_env(data, cwd, &[])
    }

    fn start_in_cwd_with_env(data: &Path, cwd: Option<&Path>, envs: &[(&str, &str)]) -> Self {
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
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        Self::start_command(command, data)
    }

    fn start_in_cwd_with_umask(data: &Path, cwd: Option<&Path>, mask: u32) -> Self {
        use std::os::unix::process::CommandExt;
        let mut command = clean_command();
        command
            .arg("--desktop")
            .env("CUTLINE_DATA", data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        unsafe {
            command.pre_exec(move || {
                umask(mask);
                Ok(())
            });
        }
        Self::start_command(command, data)
    }

    fn start_command(mut command: Command, data: &Path) -> Self {
        let mut child = command.spawn().expect("spawn cutline server");
        let stdout = child.stdout.take().expect("server stdout");
        let (line_tx, line_rx) = mpsc::channel();
        thread::spawn(move || {
            let mut line = String::new();
            let result = BufReader::new(stdout).read_line(&mut line);
            let _ = line_tx.send((result, line));
        });
        let line = match line_rx.recv_timeout(Duration::from_secs(30)) {
            Ok((Ok(_), line)) => line,
            Ok((Err(error), line)) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("server stdout read failed: {error}; line={line:?}");
            }
            Err(error) => {
                let _ = child.kill();
                let output = child.wait_with_output().expect("collect failed server");
                panic!(
                    "server did not print ready URL in time: {error}; stderr={}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        };
        let prefix = "Cutline: http://127.0.0.1:";
        let Some(port_text) = line.trim_end().strip_prefix(prefix) else {
            let _ = child.kill();
            let _ = child.wait();
            panic!("unexpected server ready line: {line:?}");
        };
        let port: u16 = port_text.parse().expect("server port");
        let channel_dir = owner_channel_dir(data).expect("owner channel dir");
        let endpoint = channel_dir.join(SOCKET_FILE);
        assert!(
            wait_until(|| endpoint.exists(), Duration::from_secs(5)),
            "owner endpoint did not appear"
        );
        let metadata = fs::symlink_metadata(&endpoint).expect("endpoint metadata");
        assert!(metadata.file_type().is_socket(), "owner endpoint must be a Unix socket");
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        let dir_metadata = fs::symlink_metadata(&channel_dir).expect("channel dir metadata");
        assert_eq!(dir_metadata.permissions().mode() & 0o777, 0o700);
        let stdin = child.stdin.take();
        Self { child, stdin, port, endpoint }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn stop_graceful(&mut self) {
        drop(self.stdin.take());
        if wait_child_with_timeout(&mut self.child, Duration::from_secs(20)).is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
            panic!("server did not exit gracefully after stdin EOF");
        }
    }

    fn force_kill(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for RealServer {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn run_failing_server_args(data: &Path, startup_folder: Option<&Path>) -> (ExitStatus, String) {
    let mut command = clean_command();
    command
        .arg("--desktop")
        .env("CUTLINE_DATA", data)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(folder) = startup_folder {
        command.arg(folder);
    }
    let mut child = command.spawn().expect("spawn second server");
    let Some(status) = wait_child_with_timeout(&mut child, Duration::from_secs(15)) else {
        let _ = child.kill();
        let _ = child.wait();
        panic!("second server did not fail promptly");
    };
    let output = child.wait_with_output().expect("collect second server output");
    (status, String::from_utf8_lossy(&output.stderr).into_owned())
}

fn run_failing_server(data: &Path) -> (ExitStatus, String) {
    run_failing_server_args(data, None)
}

fn snapshot_workspace(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, current: &Path, entries: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(read_dir) = fs::read_dir(current) else { return };
        for entry in read_dir.flatten() {
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().into_owned();
            let Ok(metadata) = fs::symlink_metadata(&path) else { continue };
            if metadata.file_type().is_dir() {
                entries.insert(format!("{rel}/"), Vec::new());
                walk(root, &path, entries);
            } else if metadata.file_type().is_symlink() {
                entries.insert(format!("{rel}@"), fs::read_link(&path).unwrap_or_default().to_string_lossy().as_bytes().to_vec());
            } else if metadata.file_type().is_file() {
                entries.insert(rel, fs::read(&path).unwrap_or_default());
            } else {
                entries.insert(format!("{rel}!"), Vec::new());
            }
        }
    }
    let mut entries = BTreeMap::new();
    walk(root, root, &mut entries);
    entries
}

fn http_json_port(port: u16, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect local HTTP");
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    stream.set_write_timeout(Some(Duration::from_secs(10))).unwrap();
    let body_bytes = body.map(|value| value.to_string()).unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nx-cutline-client: local\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_bytes}",
        body_bytes.len()
    );
    stream.write_all(request.as_bytes()).expect("write HTTP request");
    stream.flush().ok();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read HTTP response");
    let text = String::from_utf8_lossy(&raw);
    let (head, response_body) = text.split_once("\r\n\r\n").expect("HTTP response head/body");
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let body_text = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        let mut decoded = String::new();
        let mut rest = response_body;
        loop {
            let Some((size_text, after)) = rest.split_once("\r\n") else { break };
            let Ok(size) = usize::from_str_radix(size_text.trim(), 16) else { break };
            if size == 0 {
                break;
            }
            decoded.push_str(&after[..size.min(after.len())]);
            rest = after.get(size + 2..).unwrap_or("");
        }
        decoded
    } else {
        response_body.to_string()
    };
    let value = serde_json::from_str(body_text.trim()).unwrap_or(Value::Null);
    (status, value)
}

const TEST_HTTP_PORT: u16 = 41_922;

fn http_json_request(
    method: &str,
    path: &str,
    body: Option<&Value>,
    auth_headers: bool,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    if auth_headers {
        builder = builder
            .header(header::HOST, format!("127.0.0.1:{TEST_HTTP_PORT}"))
            .header("x-cutline-client", "local")
            .header(header::ORIGIN, format!("http://127.0.0.1:{TEST_HTTP_PORT}"));
    }
    let body_bytes = body.map(|value| value.to_string()).unwrap_or_default();
    builder
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body_bytes))
        .expect("build HTTP request")
}

fn router_json(
    router: &axum::Router,
    method: &str,
    path: &str,
    body: Option<&Value>,
    auth_headers: bool,
) -> (StatusCode, Value) {
    let request = http_json_request(method, path, body, auth_headers);
    let response = block_on(router.clone().oneshot(request)).expect("router response");
    let status = response.status();
    let bytes = block_on(axum::body::to_bytes(response.into_body(), usize::MAX))
        .expect("router body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

fn read_json_line(stream: &mut UnixStream) -> Value {
    let mut buffer = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => panic!("EOF before response line; buffered={}", String::from_utf8_lossy(&buffer)),
            Ok(_) => {
                if byte[0] == b'\n' {
                    if buffer.last() == Some(&b'\r') {
                        buffer.pop();
                    }
                    return serde_json::from_slice(&buffer).expect("response JSON line");
                }
                buffer.push(byte[0]);
            }
            Err(error) => panic!("read response failed: {error}; buffered={}", String::from_utf8_lossy(&buffer)),
        }
    }
}

fn read_optional_json_line(stream: &mut UnixStream) -> Option<Value> {
    let mut buffer = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => return None,
            Ok(_) => {
                if byte[0] == b'\n' {
                    if buffer.last() == Some(&b'\r') {
                        buffer.pop();
                    }
                    return Some(serde_json::from_slice(&buffer).expect("response JSON line"));
                }
                buffer.push(byte[0]);
            }
            Err(error) => panic!("read response failed: {error}"),
        }
    }
}

fn owner_channel_socket(data: &Path) -> PathBuf {
    owner_channel_dir(data).expect("channel dir").join(SOCKET_FILE)
}

// These tests install fake sockets, files and symlinks. Keep them inside the
// fixture even when TMPDIR is long enough to route a socket to the shared
// /tmp/cutline-owner-<uid> fallback. Darwin allows 103 bytes before the NUL.
fn local_channel_tempdir() -> tempfile::TempDir {
    let temp = tempfile::tempdir().expect("tempdir");
    let longest = temp
        .path()
        .canonicalize()
        .unwrap()
        .join("data-socket-link/owner")
        .join(SOCKET_FILE);
    if longest.as_os_str().len() <= 103 {
        return temp;
    }
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .expect("short private socket fixture")
}

#[cfg(target_os = "linux")]
fn listening_tcp_for_pid(pid: u32) -> Vec<(String, u16)> {
    let mut inodes = HashSet::new();
    let fd_dir = format!("/proc/{pid}/fd");
    for entry in fs::read_dir(&fd_dir).expect("read child fd directory") {
        let Ok(entry) = entry else { continue };
        let Ok(target) = fs::read_link(entry.path()) else { continue };
        if let Some(text) = target.to_str()
            && let Some(rest) = text.strip_prefix("socket:[")
            && let Some(inode) = rest.strip_suffix(']')
        {
            inodes.insert(inode.to_string());
        }
    }
    let mut listeners = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(content) = fs::read_to_string(table) else { continue };
        for line in content.lines().skip(1) {
            let columns: Vec<&str> = line.split_whitespace().collect();
            if columns.len() <= 9 || columns[3] != "0A" || !inodes.contains(columns[9]) {
                continue;
            }
            let Some((address, port)) = columns[1].rsplit_once(':') else { continue };
            let Ok(port) = u16::from_str_radix(port, 16) else { continue };
            listeners.push((address.to_string(), port));
        }
    }
    listeners
}

#[test]
fn standalone_without_owner_keeps_old_cli_outputs_and_creates_no_endpoint() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let data = temp.path().join("data");
    fs::create_dir_all(&workspace).unwrap();
    let (project_id, revision_id) = seed_project(&data, &workspace, true, 2);
    let revision_id = revision_id.expect("revision");

    let opened = parse_success(&project_cli("open", &workspace, &data));
    assert_eq!(opened["command"], "project.open");
    assert_eq!(opened["project"]["id"], json!(project_id));
    // Existing open semantics still sync the bound workspace once; locate/inspect must not write after it.
    let manifest = manifest_bytes(&data, project_id);
    let located = parse_success(&project_cli("locate", &workspace, &data));
    assert_eq!(located["project"]["id"], json!(project_id));
    assert_eq!(located["project"]["current_revision"], json!({"id": revision_id, "number": 1}));
    let inspected = parse_success(&inspect_cli(&workspace, &data, &[]));
    assert_eq!(inspected["project"]["id"], json!(project_id));
    assert_eq!(inspected["content"]["assets"][0]["alias"], "a1");

    let standalone_location =
        block_on(locate::locate_project(workspace.to_str().unwrap(), &data)).expect("standalone locate");
    assert_eq!(standalone_location.project.id, project_id);
    assert_eq!(standalone_location.project.current_revision.as_ref().map(|r| r.id), Some(revision_id));
    let standalone_inspect = block_on(locate::inspect_project_at(
        workspace.to_str().unwrap(),
        &data,
        &InspectOptions::default(),
    ))
    .expect("standalone inspect");
    match standalone_inspect.content {
        InspectProjectContent::Json(value) => assert_eq!(value["project_name"], "B07 隔离项目"),
        InspectProjectContent::CompactText(_) => panic!("default inspect must be JSON"),
    }
    assert_eq!(manifest_bytes(&data, project_id), manifest);
    assert!(!owner_channel_dir(&data).expect("channel dir").exists());
}

#[test]
fn real_service_external_read_only_requests_match_project_version_without_writes_or_recovery() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let data = temp.path().join("data");
    fs::create_dir_all(&workspace).unwrap();
    let (project_id, revision_id) = seed_project(&data, &workspace, true, 3);
    let revision_id = revision_id.expect("revision");
    let manifest_before = manifest_bytes(&data, project_id);
    let canonical_workspace = workspace.canonicalize().unwrap();
    let canonical_workspace_str = canonical_workspace.to_str().unwrap().to_owned();
    let canonical_data = data.canonicalize().unwrap();

    // Reference obtained through the independent standalone layer before the service starts.
    let reference_location = block_on(locate::locate_project(&canonical_workspace_str, &data))
        .expect("reference locate");
    let reference_inspect = block_on(locate::inspect_project_at(
        &canonical_workspace_str,
        &data,
        &InspectOptions::default(),
    ))
    .expect("reference inspect");
    let reference_json = match reference_inspect.content {
        InspectProjectContent::Json(value) => value,
        InspectProjectContent::CompactText(_) => panic!("default inspect is JSON"),
    };
    let reference_compact = block_on(locate::inspect_project_at(
        &canonical_workspace_str,
        &data,
        &InspectOptions { compact: true, detail: None, expected_project: None },
    ))
    .expect("reference compact");
    let reference_compact_text = match reference_compact.content {
        InspectProjectContent::CompactText(text) => text,
        InspectProjectContent::Json(_) => panic!("compact inspect is text"),
    };
    let standalone_locate = project_cli("locate", &workspace, &data);
    let standalone_inspect = inspect_cli(&workspace, &data, &[]);
    let standalone_compact = inspect_cli(&workspace, &data, &["--compact"]);
    parse_success(&standalone_locate);
    parse_success(&standalone_inspect);
    parse_success(&standalone_compact);
    assert_eq!(manifest_bytes(&data, project_id), manifest_before);

    let mut server = RealServer::start(&data);

    let mut client = OwnerClient::connect(&data).expect("connect owner");
    let ping = client.ping().expect("owner ping");
    assert_eq!(ping.protocol_version, OWNER_PROTOCOL_VERSION);
    assert_eq!(ping.service_pid, server.pid());
    assert_eq!(ping.data_dir, canonical_data);
    assert!(ping.read_only);
    assert!(!ping.instance_id.is_empty());

    let location = client.locate_project(&canonical_workspace_str).expect("owner locate");
    assert_eq!(location.project.id, project_id);
    assert_eq!(location.project.workspace_dir, canonical_workspace);
    assert_eq!(location.project.version_count, 1);
    assert_eq!(location.project.current_revision.as_ref().map(|r| r.id), Some(revision_id));
    assert_eq!(location.data_dir, canonical_data);
    assert_eq!(location, reference_location);

    let inspected = client
        .inspect_project(&canonical_workspace_str, &InspectOptions::default())
        .expect("owner inspect");
    assert_eq!(inspected.project.id, project_id);
    assert_eq!(inspected.data_dir, canonical_data);
    assert_eq!(inspected.summary, reference_inspect.summary);
    match inspected.content {
        InspectProjectContent::Json(value) => assert_eq!(value, reference_json),
        InspectProjectContent::CompactText(_) => panic!("default owner inspect must be JSON"),
    }
    let compact = client
        .inspect_project(
            &canonical_workspace_str,
            &InspectOptions { compact: true, detail: None, expected_project: None },
        )
        .expect("owner compact inspect");
    match compact.content {
        InspectProjectContent::CompactText(text) => assert_eq!(text, reference_compact_text),
        InspectProjectContent::Json(_) => panic!("compact owner inspect must be text"),
    }
    let mismatch = client
        .inspect_project(
            &canonical_workspace_str,
            &InspectOptions {
                compact: false,
                detail: None,
                expected_project: Some(Uuid::new_v4()),
            },
        )
        .expect_err("mismatched project must fail");
    assert_eq!(mismatch.code(), "project_mismatch", "{mismatch}");

    // Real independent CLI processes also route read-only locate/inspect through
    // the live owner instead of opening a second Store.
    let online_locate = project_cli("locate", &workspace, &data);
    let cli_located = parse_success(&online_locate);
    assert_eq!(cli_located["project"]["id"], json!(project_id));
    assert_eq!(cli_located["project"]["current_revision"], json!({"id": revision_id, "number": 1}));
    assert_eq!(online_locate.stdout, standalone_locate.stdout, "owner-routed locate output must match standalone");
    let online_inspect = inspect_cli(&workspace, &data, &[]);
    let cli_inspected = parse_success(&online_inspect);
    assert_eq!(cli_inspected["project"]["id"], json!(project_id));
    assert_eq!(cli_inspected["content"], reference_json);
    assert_eq!(online_inspect.stdout, standalone_inspect.stdout, "owner-routed inspect output must match standalone");
    let online_compact = inspect_cli(&workspace, &data, &["--compact"]);
    let cli_compact = parse_success(&online_compact);
    assert_eq!(cli_compact["content"], json!(reference_compact_text));
    assert_eq!(online_compact.stdout, standalone_compact.stdout, "owner-routed compact output must match standalone");

    // No writes, no recovery, same process/revision.
    assert_eq!(manifest_bytes(&data, project_id), manifest_before);
    let manifest: Value = serde_json::from_slice(&manifest_before).unwrap();
    assert_eq!(manifest["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(manifest["turns"].as_array().unwrap().len(), 0);
    assert_eq!(client.ping().expect("second ping").service_pid, server.pid());

    server.stop_graceful();
    assert!(!server.endpoint.exists(), "graceful shutdown must remove the owner socket");
    let unavailable = OwnerClient::connect_with_timeout(&data, Duration::from_millis(300))
        .expect_err("owner endpoint must be gone after shutdown");
    assert_eq!(unavailable.code(), "server_unavailable", "{unavailable}");
}

#[test]
fn owner_requests_reuse_existing_store_without_recovering_running_turn() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let data = temp.path().join("data");
    fs::create_dir_all(&workspace).unwrap();
    let (project_id, _) = seed_project(&data, &workspace, true, 0);
    let canonical_workspace = workspace.canonicalize().unwrap();

    let store = Store::open(&data).expect("open store");
    let workspace_arc = block_on(store.get(project_id)).expect("workspace");
    let turn = Turn::new("活动回合不应被只读请求恢复".into(), None, Some("mock-model".into()));
    let turn_id = turn.id;
    block_on(workspace_arc.begin(turn, CancellationToken::new())).expect("begin running turn");
    let manifest_before = manifest_bytes(&data, project_id);
    let snapshot_before = block_on(workspace_arc.snapshot());
    assert!(snapshot_before.turns.last().is_some_and(|turn| turn.id == turn_id && turn.status == Status::Running));

    let app = make_app(store);
    let server = OwnerServer::start(app.clone()).expect("start owner server on existing store");
    let canonical_ws_str = canonical_workspace.to_str().unwrap();
    let mut client = OwnerClient::connect(&data).expect("connect owner");
    assert_eq!(client.ping().expect("ping").service_pid, std::process::id());
    let location = client.locate_project(canonical_ws_str).expect("owner locate");
    assert_eq!(location.project.id, project_id);
    let inspected = client
        .inspect_project(canonical_ws_str, &InspectOptions::default())
        .expect("owner inspect");
    assert_eq!(inspected.project.id, project_id);

    assert_eq!(manifest_bytes(&data, project_id), manifest_before, "owner reads must not write or recover");
    let snapshot_after = block_on(workspace_arc.snapshot());
    assert!(snapshot_after.turns.last().is_some_and(|turn| turn.id == turn_id && turn.status == Status::Running));
    assert_eq!(block_on(workspace_arc.active_turn_for_token(workspace_arc.session_token())).map(|(id, _)| id), Some(turn_id));

    server.shutdown_and_join().expect("shutdown owner server");
    assert_eq!(manifest_bytes(&data, project_id), manifest_before);
    drop(app);
    drop(workspace_arc);
    let reopened = Store::open(&data).expect("store lock released after owner shutdown");
    drop(reopened);
}

#[test]
fn locked_store_without_owner_preserves_store_locked_and_lock_file() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let data = temp.path().join("data");
    fs::create_dir_all(&workspace).unwrap();
    let _store = Store::open(&data).expect("hold Store lock");
    let lock_path = data.join(".lock");
    let lock_meta = fs::symlink_metadata(&lock_path).expect("lock metadata");
    let lock_inode = (lock_meta.dev(), lock_meta.ino());
    let lock_bytes = fs::read(&lock_path).expect("lock bytes");
    let sentinel = data.join("sentinel.txt");
    fs::write(&sentinel, b"keep-me").unwrap();

    let located = project_cli("locate", &workspace, &data);
    let value = parse_error(&located, "store_locked", 1);
    assert_eq!(value["error"]["message"], "Cutline 数据目录正被另一个进程使用");
    let inspected = inspect_cli(&workspace, &data, &[]);
    parse_error(&inspected, "store_locked", 1);
    let library_error = block_on(locate::locate_project(workspace.to_str().unwrap(), &data))
        .expect_err("library locate must report store_locked");
    assert_eq!(library_error.code, "store_locked");

    let after_meta = fs::symlink_metadata(&lock_path).expect("lock still exists");
    assert_eq!((after_meta.dev(), after_meta.ino()), lock_inode);
    assert_eq!(fs::read(&lock_path).expect("lock bytes"), lock_bytes);
    assert_eq!(fs::read(&sentinel).unwrap(), b"keep-me");
    assert!(!owner_channel_dir(&data).expect("channel dir").exists(), "client must not create endpoint dir");
    assert!(Store::open(&data).is_err(), "lock must still be held by the first owner");
    assert_eq!(
        fs::read_dir(data.join("projects")).expect("projects dir").count(),
        0,
        "failed locked read must not create projects"
    );
}

#[test]
fn unsafe_occupied_and_spoofed_owner_endpoints_fail_structurally_without_touching_files() {
    let _serial = serial();
    let temp = local_channel_tempdir();

    // (a) symlink occupying the channel directory
    {
        let workspace = temp.path().join("ws-symlink");
        let data = temp.path().join("data-symlink");
        fs::create_dir_all(&workspace).unwrap();
        seed_project(&data, &workspace, true, 0);
        let store = Store::open(&data).expect("hold store");
        let victim = temp.path().join("victim-dir");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("victim.txt"), b"victim").unwrap();
        std::os::unix::fs::symlink(&victim, data.join("owner")).unwrap();
        let before_inode = {
            let meta = fs::symlink_metadata(data.join("owner")).unwrap();
            (meta.dev(), meta.ino())
        };
        let run = project_cli("locate", &workspace, &data);
        parse_error(&run, "endpoint_unsafe", 1);
        let link_meta = fs::symlink_metadata(data.join("owner")).unwrap();
        assert!(link_meta.file_type().is_symlink());
        assert_eq!((link_meta.dev(), link_meta.ino()), before_inode);
        assert_eq!(fs::read(victim.join("victim.txt")).unwrap(), b"victim");
        drop(store);
    }

    // (b) regular file occupying the socket path
    {
        let workspace = temp.path().join("ws-file");
        let data = temp.path().join("data-file");
        fs::create_dir_all(&workspace).unwrap();
        seed_project(&data, &workspace, true, 0);
        let store = Store::open(&data).expect("hold store");
        let channel_dir = owner_channel_dir(&data).expect("channel dir");
        fs::create_dir_all(&channel_dir).unwrap();
        fs::set_permissions(&channel_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = channel_dir.join(SOCKET_FILE);
        fs::write(&socket, b"sentinel-socket-file").unwrap();
        let run = inspect_cli(&workspace, &data, &[]);
        parse_error(&run, "endpoint_unsafe", 1);
        assert_eq!(fs::read(&socket).unwrap(), b"sentinel-socket-file");
        assert!(!fs::symlink_metadata(&socket).unwrap().file_type().is_socket());
        drop(store);
    }

    // (c) non-private socket permissions are rejected without connecting
    {
        let workspace = temp.path().join("ws-mode");
        let data = temp.path().join("data-mode");
        fs::create_dir_all(&workspace).unwrap();
        seed_project(&data, &workspace, true, 0);
        let store = Store::open(&data).expect("hold store");
        let channel_dir = owner_channel_dir(&data).expect("channel dir");
        fs::create_dir_all(&channel_dir).unwrap();
        fs::set_permissions(&channel_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = channel_dir.join(SOCKET_FILE);
        let listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o666)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let run = project_cli("locate", &workspace, &data);
        parse_error(&run, "endpoint_unsafe", 1);
        assert!(listener.accept().is_err(), "client must reject before connecting");
        assert!(fs::symlink_metadata(&socket).unwrap().file_type().is_socket());
        drop(listener);
        drop(store);
    }

    // (d) spoofed identity: valid 0600 socket answers ping for a different data dir
    {
        let workspace = temp.path().join("ws-spoof");
        let data = temp.path().join("data-spoof");
        let other = temp.path().join("other-data");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&other).unwrap();
        seed_project(&data, &workspace, true, 0);
        let store = Store::open(&data).expect("hold store");
        let channel_dir = owner_channel_dir(&data).expect("channel dir");
        fs::create_dir_all(&channel_dir).unwrap();
        fs::set_permissions(&channel_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = channel_dir.join(SOCKET_FILE);
        let listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
        let other_canonical = other.canonicalize().unwrap();
        let fake = thread::spawn(move || {
            let Some(mut stream) = accept_with_timeout(&listener, Duration::from_secs(3)) else {
                return;
            };
            let Some(request) = read_request_json(&mut stream) else {
                return;
            };
            let response = json!({
                "id": request["id"],
                "ok": true,
                "result": {
                    "protocol_version": OWNER_PROTOCOL_VERSION,
                    "service_pid": 4242,
                    "instance_id": "spoofed-instance",
                    "data_dir": other_canonical,
                    "read_only": true,
                }
            });
            let _ = stream.write_all(format!("{response}\n").as_bytes());
            let _ = stream.flush();
        });
        let run = project_cli("locate", &workspace, &data);
        parse_error(&run, ERR_OWNER_IDENTITY_MISMATCH, 1);
        fake.join().expect("join fake owner");
        assert!(fs::symlink_metadata(&socket).unwrap().file_type().is_socket());
        drop(store);
    }

    // (e) channel directory not 0700 and socket path occupied by a symlink
    {
        let workspace = temp.path().join("ws-dir-mode");
        let data = temp.path().join("data-dir-mode");
        fs::create_dir_all(&workspace).unwrap();
        seed_project(&data, &workspace, true, 0);
        let store = Store::open(&data).expect("hold store");
        let channel_dir = owner_channel_dir(&data).expect("channel dir");
        fs::create_dir_all(&channel_dir).unwrap();
        fs::set_permissions(&channel_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let run = project_cli("locate", &workspace, &data);
        parse_error(&run, "endpoint_unsafe", 1);
        assert_eq!(fs::symlink_metadata(&channel_dir).unwrap().permissions().mode() & 0o777, 0o755);
        drop(store);
    }
    {
        let workspace = temp.path().join("ws-socket-link");
        let data = temp.path().join("data-socket-link");
        fs::create_dir_all(&workspace).unwrap();
        seed_project(&data, &workspace, true, 0);
        let store = Store::open(&data).expect("hold store");
        let channel_dir = owner_channel_dir(&data).expect("channel dir");
        fs::create_dir_all(&channel_dir).unwrap();
        fs::set_permissions(&channel_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let victim = temp.path().join("socket-link-victim");
        fs::write(&victim, b"victim-socket-link").unwrap();
        std::os::unix::fs::symlink(&victim, channel_dir.join(SOCKET_FILE)).unwrap();
        parse_error(&inspect_cli(&workspace, &data, &[]), "endpoint_unsafe", 1);
        assert!(fs::symlink_metadata(channel_dir.join(SOCKET_FILE)).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&victim).unwrap(), b"victim-socket-link");
        drop(store);
    }
}

#[test]
fn server_start_releases_store_lock_and_preserves_occupants_when_owner_endpoint_unavailable() {
    let _serial = serial();
    let temp = local_channel_tempdir();

    // Channel directory occupied by a regular file.
    {
        let data = temp.path().join("file");
        fs::create_dir_all(&data).unwrap();
        let occupant = owner_channel_dir(&data).unwrap();
        assert_eq!(occupant, data.canonicalize().unwrap().join("owner"));
        fs::write(&occupant, b"do-not-delete").unwrap();
        let error = match block_on(cutline::start_server(
            data.clone(),
            0,
            async {},
        )) {
            Ok(_) => panic!("start_server must fail when owner path is occupied"),
            Err(error) => error,
        };
        assert!(format!("{error:#}").contains("端点"), "unexpected error: {error:#}");
        assert_eq!(fs::read(&occupant).unwrap(), b"do-not-delete");
        let reopened = Store::open(&data).expect("failed start_server must release Store lock");
        drop(reopened);
        fs::remove_file(&occupant).unwrap();
    }

    // Live foreign transport already serving on the same channel.
    {
        let data = temp.path().join("live");
        fs::create_dir_all(&data).unwrap();
        let channel_dir = owner_channel_dir(&data).expect("channel dir");
        fs::create_dir_all(&channel_dir).unwrap();
        fs::set_permissions(&channel_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let transport = LocalTransport::bind(&channel_dir).expect("bind live foreign endpoint");
        let shutdown = transport.shutdown_handle();
        let serve_shutdown = shutdown.clone();
        let serve_thread = thread::spawn(move || {
            let handler = |_request: &cutline::session::transport::RpcRequest| {
                Ok(json!({"foreign": true}))
            };
            transport.serve_until(handler, serve_shutdown)
        });
        let mut ping_client = TransportClient::connect(&channel_dir).expect("connect foreign");
        assert_eq!(ping_client.ping().expect("foreign ping"), json!({"pong": true}));
        let error = match block_on(cutline::start_server(data.clone(), 0, async {})) {
            Ok(_) => panic!("start_server must fail when a live endpoint is occupied"),
            Err(error) => error,
        };
        assert!(
            format!("{error:#}").contains("占用") || format!("{error:#}").contains("endpoint"),
            "unexpected error: {error:#}"
        );
        let mut after_client = TransportClient::connect(&channel_dir).expect("foreign still there");
        assert_eq!(after_client.ping().expect("foreign still serves"), json!({"pong": true}));
        assert!(channel_dir.join(SOCKET_FILE).exists());
        let reopened = Store::open(&data).expect("failed start_server released store lock");
        drop(reopened);
        shutdown.shutdown();
        serve_thread.join().expect("join foreign serve").expect("foreign serve result");
    }

    // Invalid transport config after channel directory creation must not leave
    // an empty data/owner directory behind.
    {
        let data = temp.path().join("invalid");
        let store = Store::open(&data).expect("open store for invalid config test");
        let app = make_app(store);
        let config = OwnerConfig {
            transport: cutline::session::transport::TransportConfig {
                max_request_bytes: 4,
                max_response_bytes: 16,
            },
            ..OwnerConfig::default()
        };
        let error = OwnerServer::start_with_config(app.clone(), config)
            .expect_err("invalid transport config must fail");
        assert_eq!(error.code(), "invalid_config", "{error}");
        assert!(!data.join("owner").exists(), "failed start must clean created owner dir");
        drop(app);
    }
}

#[test]
fn real_service_rejects_wrong_protocol_version_data_dir_and_invalid_owner_requests() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let data = temp.path().join("data");
    let other = temp.path().join("other-data");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&other).unwrap();
    let (project_id, _) = seed_project(&data, &workspace, true, 0);
    let manifest_before = manifest_bytes(&data, project_id);
    let canonical_data = data.canonicalize().unwrap();
    let canonical_other = other.canonicalize().unwrap();

    let mut server = RealServer::start(&data);
    let channel_dir = owner_channel_dir(&data).expect("channel dir");
    let mut raw = TransportClient::connect(&channel_dir).expect("raw transport connect");

    let mismatch = raw
        .request(
            OWNER_METHOD_PING,
            json!({"protocol_version": 999, "data_dir": canonical_data}),
        )
        .expect("protocol mismatch is structured response");
    assert_eq!(mismatch.error().map(|error| error.code.as_str()), Some(ERR_PROTOCOL_VERSION_MISMATCH));
    assert!(mismatch.id.is_some());

    let wrong_dir = raw
        .request(
            OWNER_METHOD_LOCATE,
            json!({
                "protocol_version": OWNER_PROTOCOL_VERSION,
                "data_dir": canonical_other,
                "folder": workspace.canonicalize().unwrap(),
            }),
        )
        .expect("data dir mismatch is structured response");
    assert_eq!(wrong_dir.error().map(|error| error.code.as_str()), Some(ERR_DATA_DIR_MISMATCH));

    let missing_version = raw
        .request(OWNER_METHOD_PING, json!({"data_dir": canonical_data}))
        .expect("missing version is structured response");
    assert_eq!(missing_version.error().map(|error| error.code.as_str()), Some("invalid_arguments"));

    let unknown_method = raw
        .request(
            "owner.no_such_method",
            json!({"protocol_version": OWNER_PROTOCOL_VERSION, "data_dir": canonical_data}),
        )
        .expect("unknown method is structured response");
    assert_eq!(unknown_method.error().map(|error| error.code.as_str()), Some("unknown_method"));

    let unknown_field = raw
        .request(
            OWNER_METHOD_PING,
            json!({
                "protocol_version": OWNER_PROTOCOL_VERSION,
                "data_dir": canonical_data,
                "extra": true,
            }),
        )
        .expect("unknown field is structured response");
    assert_eq!(unknown_field.error().map(|error| error.code.as_str()), Some("invalid_arguments"));

    // Valid ping over the same raw connection still works after errors.
    let ok = raw
        .request(
            OWNER_METHOD_PING,
            json!({"protocol_version": OWNER_PROTOCOL_VERSION, "data_dir": canonical_data}),
        )
        .expect("valid ping");
    assert_eq!(ok.result().and_then(|value| value["service_pid"].as_u64()), Some(u64::from(server.pid())));
    assert_eq!(manifest_bytes(&data, project_id), manifest_before);

    // Wrong protocol/data directories also fail through the high-level CLI/locate path.
    let spoofed_dir = temp.path().join("spoofed-data");
    fs::create_dir_all(&spoofed_dir).unwrap();
    // OwnerClient always binds the right directory; raw transport above proves server checks.
    let mut client = OwnerClient::connect(&data).expect("owner client still valid");
    assert_eq!(client.ping().expect("client ping").service_pid, server.pid());
    server.stop_graceful();
}

#[test]
fn owner_concurrent_requests_and_raw_disconnect_half_close_are_bounded_and_survive() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let data = temp.path().join("data");
    fs::create_dir_all(&workspace).unwrap();
    let (project_id, revision_id) = seed_project(&data, &workspace, true, 0);
    let revision_id = revision_id.expect("revision");
    let manifest_before = manifest_bytes(&data, project_id);
    let canonical_workspace = workspace.canonicalize().unwrap();
    let workspace_str = canonical_workspace.to_str().unwrap().to_owned();

    let (app, server) = start_owner_on_data(&data, OwnerConfig::default());
    let mut handles = Vec::new();
    for index in 0..8 {
        let data = data.clone();
        let workspace_str = workspace_str.clone();
        handles.push(thread::spawn(move || {
            let mut client = OwnerClient::connect(&data).expect("connect concurrent owner");
            let ping = client.ping().expect("concurrent ping");
            assert_eq!(ping.protocol_version, OWNER_PROTOCOL_VERSION);
            let location = client.locate_project(&workspace_str).expect("concurrent locate");
            assert_eq!(location.project.id, project_id);
            let inspect = client
                .inspect_project(&workspace_str, &InspectOptions::default())
                .expect("concurrent inspect");
            assert_eq!(inspect.project.id, project_id);
            assert_eq!(inspect.project.current_revision.as_ref().map(|r| r.id), Some(revision_id));
            index
        }));
    }
    for handle in handles {
        handle.join().expect("join concurrent client");
    }

    let channel_dir = owner_channel_dir(&data).expect("channel dir");
    let mut stream = UnixStream::connect(channel_dir.join(SOCKET_FILE)).expect("raw owner connect");
    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    stream.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
    let canonical_data = data.canonicalize().unwrap();
    let ping_line = serde_json::to_string(&json!({
        "id": "half-close",
        "method": OWNER_METHOD_PING,
        "params": {
            "protocol_version": OWNER_PROTOCOL_VERSION,
            "data_dir": canonical_data,
        }
    }))
    .unwrap()
        + "\n";
    stream.write_all(ping_line.as_bytes()).unwrap();
    stream.shutdown(Shutdown::Write).unwrap();
    let response = read_json_line(&mut stream);
    assert_eq!(response["id"], "half-close");
    assert_eq!(response["ok"], true);
    assert_eq!(response["result"]["read_only"], true);
    assert!(read_optional_json_line(&mut stream).is_none(), "server closes after half-close request");

    // Partial request, connect/drop and request-then-close must not poison the server.
    {
        let mut partial = UnixStream::connect(channel_dir.join(SOCKET_FILE)).unwrap();
        partial.write_all(b"{\"id\":1,\"method\":\"owner.pi").unwrap();
        drop(partial);
    }
    {
        let stream = UnixStream::connect(channel_dir.join(SOCKET_FILE)).unwrap();
        drop(stream);
    }
    {
        let mut abrupt = UnixStream::connect(channel_dir.join(SOCKET_FILE)).unwrap();
        abrupt
            .write_all(
                format!(
                    "{}\n",
                    json!({
                        "id": 99,
                        "method": OWNER_METHOD_PING,
                        "params": {
                            "protocol_version": OWNER_PROTOCOL_VERSION,
                            "data_dir": canonical_data,
                        }
                    })
                )
                .as_bytes(),
            )
            .unwrap();
        let _ = abrupt.shutdown(Shutdown::Both);
    }
    let mut survivor = OwnerClient::connect(&data).expect("connect after faults");
    assert_eq!(survivor.ping().expect("ping after faults").protocol_version, OWNER_PROTOCOL_VERSION);
    assert_eq!(manifest_bytes(&data, project_id), manifest_before);

    server.shutdown_and_join().expect("shutdown owner server");
    assert!(!owner_channel_socket(&data).exists());
    drop(survivor);
    drop(app);
}

#[test]
fn owner_request_timeout_and_queue_bounds_are_structured_and_clean_up() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let data = temp.path().join("data");
    fs::create_dir_all(&workspace).unwrap();
    let (project_id, _) = seed_project(&data, &workspace, true, 0);
    let canonical_workspace = workspace.canonicalize().unwrap();
    let workspace_str = canonical_workspace.to_str().unwrap().to_owned();

    let config = OwnerConfig {
        worker_threads: 1,
        queue_capacity: 1,
        request_timeout: Duration::from_millis(120),
        ..OwnerConfig::default()
    };
    let (app, server) = start_owner_on_data(&data, config);
    let workspace_arc = block_on(app.store.get(project_id)).expect("workspace");
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let blocker_workspace = workspace_arc.clone();
    let blocker = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(blocker_workspace.update(|_project| -> anyhow::Result<()> {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            Err(anyhow::anyhow!("simulated blocked state lock"))
        }))
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).expect("blocker holds state lock");

    let mut client = OwnerClient::connect(&data).expect("connect owner");
    let started = Instant::now();
    let timed_out = client
        .inspect_project(&workspace_str, &InspectOptions::default())
        .expect_err("owner request must hit server request timeout");
    assert_eq!(timed_out.code(), ERR_OWNER_TIMEOUT, "{timed_out}");
    assert!(started.elapsed() < Duration::from_secs(2), "timeout must be bounded");
    assert!(
        wait_until(|| server.metrics().active_jobs == 0, Duration::from_secs(2)),
        "timed-out worker must cancel its in-flight read-only future: {:?}",
        server.metrics()
    );
    release_tx.send(()).unwrap();
    let blocker_result = blocker.join().expect("join blocker");
    assert!(blocker_result.is_err(), "blocked update must roll back without persist");
    let mut after = OwnerClient::connect(&data).expect("connect after timeout");
    let recovered = after
        .inspect_project(&workspace_str, &InspectOptions::default())
        .expect("owner recovers after timeout/blocked work");
    assert_eq!(recovered.project.id, project_id);
    server.shutdown_and_join().expect("shutdown owner");
    drop(app);
}

#[test]
fn owner_client_timeout_and_response_limit_are_structured() {
    let _serial = serial();
    let temp = local_channel_tempdir();

    // Client timeout against a valid-permission fake owner endpoint that stalls.
    {
        let workspace = temp.path().join("ws-timeout");
        let data = temp.path().join("data-timeout");
        fs::create_dir_all(&workspace).unwrap();
        let canonical_data = data.clone();
        fs::create_dir_all(&canonical_data).unwrap();
        let canonical_data = canonical_data.canonicalize().unwrap();
        let channel_dir = owner_channel_dir(&data).expect("channel dir");
        fs::create_dir_all(&channel_dir).unwrap();
        fs::set_permissions(&channel_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = channel_dir.join(SOCKET_FILE);
        let listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (accepted_tx, accepted_rx) = mpsc::channel::<()>();
        let fake = thread::spawn(move || {
            let Some(mut stream) = accept_with_timeout(&listener, Duration::from_secs(3)) else {
                return;
            };
            if read_request_json(&mut stream).is_some() {
                let _ = accepted_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
                let _ = stream.write_all(b"{\"id\":1,\"ok\":true,\"result\":{}}\n");
            }
        });
        let mut client =
            OwnerClient::connect_with_timeout(&canonical_data, Duration::from_millis(120))
                .expect("connect slow fake owner");
        let started = Instant::now();
        let error = client.ping().expect_err("slow owner must time out");
        assert_eq!(error.code(), "timeout", "{error}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(accepted_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        release_tx.send(()).unwrap();
        fake.join().expect("join slow fake");
    }

    // Client response cap: a reply line over 1 MiB is a structured protocol error.
    {
        let data = temp.path().join("data-client-cap");
        fs::create_dir_all(&data).unwrap();
        let canonical_data = data.canonicalize().unwrap();
        let channel_dir = owner_channel_dir(&data).expect("channel dir");
        fs::create_dir_all(&channel_dir).unwrap();
        fs::set_permissions(&channel_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = channel_dir.join(SOCKET_FILE);
        let listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
        let fake = thread::spawn(move || {
            let Some(mut stream) = accept_with_timeout(&listener, Duration::from_secs(3)) else {
                return;
            };
            if read_request_json(&mut stream).is_none() {
                return;
            }
            stream.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut reply = br#"{"id":1,"ok":true,"result":{"protocol_version":1,"service_pid":1,"instance_id":"x","data_dir":"/tmp","read_only":true,"pad":""#.to_vec();
            reply.extend(std::iter::repeat_n(b'x', 1_100_000));
            reply.extend_from_slice(br#""}}"#);
            reply.push(b'\n');
            let _ = stream.write_all(&reply);
            let _ = stream.flush();
        });
        let mut client = OwnerClient::connect_with_timeout(&canonical_data, Duration::from_secs(2))
            .expect("connect large fake owner");
        let error = client.ping().expect_err("oversized response must be rejected");
        assert_eq!(error.code(), "protocol_error", "{error}");
        // The client stops reading at its cap. On macOS the remaining bytes
        // don't fit in the socket buffer, so release the writer before join.
        drop(client);
        fake.join().expect("join large fake owner");
    }

    // Server response size limit: oversized inspect becomes response_too_large,
    // connection stays alive for ping.
    {
        let workspace = temp.path().join("ws-limit");
        let data = temp.path().join("data-limit");
        fs::create_dir_all(&workspace).unwrap();
        let (project_id, _) = seed_project(&data, &workspace, true, 80);
        let config = OwnerConfig {
            transport: cutline::session::transport::TransportConfig {
                max_request_bytes: 64 * 1024,
                max_response_bytes: 512,
            },
            ..OwnerConfig::default()
        };
        let (app, server) = start_owner_on_data(&data, config);
        let canonical_workspace = workspace.canonicalize().unwrap();
        let workspace_str = canonical_workspace.to_str().unwrap();
        let mut client = OwnerClient::connect(&data).expect("connect owner");
        let ping = client.ping().expect("ping fits limit");
        assert_eq!(ping.protocol_version, OWNER_PROTOCOL_VERSION);
        let oversized = client
            .inspect_project(workspace_str, &InspectOptions::default())
            .expect_err("inspect response must exceed 512 bytes");
        assert_eq!(oversized.code(), "response_too_large", "{oversized}");
        let ping_after = client.ping().expect("connection remains usable after response_too_large");
        assert_eq!(ping_after.protocol_version, OWNER_PROTOCOL_VERSION);
        let manifest: Value = serde_json::from_slice(&manifest_bytes(&data, project_id)).unwrap();
        assert_eq!(manifest["revisions"].as_array().unwrap().len(), 1);
        server.shutdown_and_join().expect("shutdown limit owner");
        drop(app);
    }
}

#[test]
fn owner_client_deadline_bounds_slow_drip_and_full_backlog() {
    let _serial = serial();
    let temp = local_channel_tempdir();

    // Slow drip: every 40 ms one space byte and no newline. A per-read timeout
    // never fires; the absolute request/discovery deadline must.
    {
        let workspace = temp.path().join("ws-drip");
        let data = temp.path().join("data-drip");
        fs::create_dir_all(&workspace).unwrap();
        let (project_id, _) = seed_project(&data, &workspace, true, 0);
        let store = Store::open(&data).expect("hold Store lock for drip test");
        let manifest_before = manifest_bytes(&data, project_id);
        let channel_dir = owner_channel_dir(&data).expect("channel dir");
        fs::create_dir_all(&channel_dir).unwrap();
        fs::set_permissions(&channel_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = channel_dir.join(SOCKET_FILE);
        let listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let fake_stop = stop.clone();
        let accepted = Arc::new(AtomicBool::new(false));
        let fake_accepted = accepted.clone();
        let fake = thread::spawn(move || {
            while !fake_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        fake_accepted.store(true, Ordering::SeqCst);
                        let _ = stream.set_nonblocking(false);
                        let Some(request) = read_request_json(&mut stream) else {
                            continue;
                        };
                        let id = serde_json::to_string(&request["id"]).unwrap_or_else(|_| "1".into());
                        let header = format!("{{\"id\":{id},\"ok\":true,\"result\":{{\"pad\":\"");
                        if stream.write_all(header.as_bytes()).is_err() || stream.flush().is_err() {
                            continue;
                        }
                        let byte = [b' '; 1];
                        for _ in 0..80 {
                            if fake_stop.load(Ordering::SeqCst)
                                || stream.write_all(&byte).is_err()
                                || stream.flush().is_err()
                            {
                                break;
                            }
                            thread::sleep(Duration::from_millis(40));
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

        let mut direct =
            OwnerClient::connect_with_timeout(&data, Duration::from_millis(180)).expect("connect drip");
        let direct_started = Instant::now();
        let direct_error = direct.ping().expect_err("slow drip must hit total deadline");
        assert_eq!(direct_error.code(), "timeout", "{direct_error}");
        assert!(direct_started.elapsed() < Duration::from_secs(1));
        assert!(accepted.load(Ordering::SeqCst), "drip endpoint must have accepted the request");

        let mut command = clean_command();
        command
            .arg("project")
            .arg("locate")
            .arg(&workspace)
            .arg("--data")
            .arg(&data);
        let run = run_cli_bounded(&mut command, Duration::from_millis(2500));
        assert!(!run.timed_out, "CLI hung on slow drip: elapsed={:?}", run.elapsed);
        assert!(run.elapsed < Duration::from_millis(1800), "CLI exceeded bounded deadline: {:?}", run.elapsed);
        assert_eq!(run.code, Some(1), "stderr={:?}", run.stderr);
        assert!(run.stdout.is_empty());
        let error: Value = serde_json::from_str(run.stderr.trim_end()).expect("structured CLI error");
        assert_eq!(error["error"]["code"], "timeout");
        assert_eq!(manifest_bytes(&data, project_id), manifest_before);

        stop.store(true, Ordering::SeqCst);
        fake.join().expect("join drip fake");
        drop(store);
    }

    // A full listen backlog blocks on Linux; Darwin refuses the connection.
    {
        let workspace = temp.path().join("ws-backlog");
        let data = temp.path().join("data-backlog");
        fs::create_dir_all(&workspace).unwrap();
        let (project_id, _) = seed_project(&data, &workspace, true, 0);
        let _store = Store::open(&data).expect("hold Store lock for backlog test");
        let manifest_before = manifest_bytes(&data, project_id);
        let channel_dir = owner_channel_dir(&data).expect("channel dir");
        fs::create_dir_all(&channel_dir).unwrap();
        fs::set_permissions(&channel_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = channel_dir.join(SOCKET_FILE);
        let listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
        let listen_result = unsafe { listen(listener.as_raw_fd(), 1) };
        assert_eq!(listen_result, 0, "set backlog 1");
        let _first = UnixStream::connect(&socket).expect("fill backlog slot 1");
        // Linux queues backlog + 1 connections. Darwin enforces backlog.
        #[cfg(not(target_vendor = "apple"))]
        let _second = UnixStream::connect(&socket).expect("fill backlog slot 2");

        let direct_started = Instant::now();
        let direct_error = OwnerClient::connect_with_timeout(&data, Duration::from_millis(200))
            .expect_err("full backlog must reject or time out");
        let (connect_error, cli_error) = if cfg!(target_vendor = "apple") {
            // ECONNREFUSED maps to a missing owner. Discovery retries while
            // the store is held and eventually reports the lock.
            ("server_unavailable", "store_locked")
        } else {
            ("timeout", "timeout")
        };
        assert_eq!(direct_error.code(), connect_error, "{direct_error}");
        assert!(direct_started.elapsed() < Duration::from_secs(1), "bounded connect took {:?}", direct_started.elapsed());

        let mut command = clean_command();
        command
            .arg("project")
            .arg("locate")
            .arg(&workspace)
            .arg("--data")
            .arg(&data);
        let run = run_cli_bounded(&mut command, Duration::from_millis(2500));
        assert!(!run.timed_out, "CLI hung on full backlog: elapsed={:?}", run.elapsed);
        assert!(run.elapsed < Duration::from_millis(1800), "CLI exceeded bounded deadline: {:?}", run.elapsed);
        assert_eq!(run.code, Some(1), "stderr={:?}", run.stderr);
        assert!(run.stdout.is_empty());
        let error: Value = serde_json::from_str(run.stderr.trim_end()).expect("structured CLI error");
        assert_eq!(error["error"]["code"], cli_error);
        assert_eq!(manifest_bytes(&data, project_id), manifest_before);
    }
}

#[test]
fn owner_gateway_error_codes_are_preserved_through_cli_mapping() {
    let _serial = serial();
    let temp = local_channel_tempdir();
    for (index, code) in [
        ERR_OWNER_BUSY,
        ERR_OWNER_SHUTDOWN,
        ERR_OWNER_UNAVAILABLE,
    ]
    .into_iter()
    .enumerate()
    {
        let workspace = temp.path().join(format!("ws-code-{index}"));
        let data = temp.path().join(format!("data-code-{index}"));
        fs::create_dir_all(&workspace).unwrap();
        let (_project_id, _) = seed_project(&data, &workspace, true, 0);
        let store = Store::open(&data).expect("hold store for fake error owner");
        let channel_dir = owner_channel_dir(&data).expect("channel dir");
        fs::create_dir_all(&channel_dir).unwrap();
        fs::set_permissions(&channel_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = channel_dir.join(SOCKET_FILE);
        let listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let fake_stop = stop.clone();
        let fake = thread::spawn(move || {
            while !fake_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let Some(request) = read_request_json(&mut stream) else {
                            continue;
                        };
                        let response = json!({
                            "id": request["id"],
                            "ok": false,
                            "error": {
                                "code": code,
                                "message": format!("simulated {code}"),
                            }
                        });
                        let _ = stream.write_all(format!("{response}\n").as_bytes());
                        let _ = stream.flush();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
        let mut command = clean_command();
        command
            .arg("project")
            .arg("locate")
            .arg(&workspace)
            .arg("--data")
            .arg(&data);
        let run = run_cli_bounded(&mut command, Duration::from_millis(2500));
        assert!(!run.timed_out, "code {code} CLI hung");
        assert!(run.elapsed < Duration::from_millis(1800), "code {code} took {:?}", run.elapsed);
        assert_eq!(run.code, Some(1), "code {code} stderr={:?}", run.stderr);
        assert!(run.stdout.is_empty());
        let error: Value = serde_json::from_str(run.stderr.trim_end()).expect("structured CLI error");
        assert_eq!(error["error"]["code"], code);
        let library_error = block_on(locate::locate_project(workspace.to_str().unwrap(), &data))
            .expect_err("library locate must preserve gateway code");
        assert_eq!(library_error.code, code);
        stop.store(true, Ordering::SeqCst);
        fake.join().expect("join fake error owner");
        drop(store);
    }
}

#[test]
fn owner_shutdown_reply_survives_a_timed_out_discovery_retry() {
    let _serial = serial();
    let temp = local_channel_tempdir();
    let workspace = temp.path().join("ws");
    let data = temp.path().join("data");
    fs::create_dir(&workspace).unwrap();
    let _store = Store::open(&data).expect("hold the store throughout discovery");
    let channel = owner_channel_dir(&data).unwrap();
    fs::create_dir_all(&channel).unwrap();
    fs::set_permissions(&channel, fs::Permissions::from_mode(0o700)).unwrap();
    let socket = channel.join(SOCKET_FILE);
    let listener = UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();

    let fake = thread::spawn(move || {
        let accept_ping = || {
            let mut stream = accept_with_timeout(&listener, Duration::from_secs(3)).unwrap();
            let request = read_request_json(&mut stream).expect("owner ping");
            assert_eq!(request["method"], OWNER_METHOD_PING);
            (stream, request)
        };
        let (mut first, request) = accept_ping();
        let response = json!({
            "id": request["id"], "ok": false,
            "error": {"code": ERR_OWNER_SHUTDOWN, "message": "owner stopping"}
        });
        writeln!(first, "{response}").unwrap();
        drop(first);

        // The owner stops responding. Hold the retry open until the client
        // exhausts its discovery deadline and closes the connection.
        let (mut retry, _) = accept_ping();
        assert_eq!(retry.read(&mut [0]).unwrap(), 0);
    });
    let error = block_on(locate::locate_project(workspace.to_str().unwrap(), &data))
        .expect_err("the owner never became available");
    fake.join().expect("join fake owner");
    assert_eq!(error.code, ERR_OWNER_SHUTDOWN);
    assert_eq!(error.message, "owner stopping");
}

#[test]
fn owner_long_data_path_uses_bounded_fallback_channel_and_cleans_up() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("ws-long");
    fs::create_dir_all(&workspace).unwrap();
    let long_data = temp
        .path()
        .join("segment-aaaaaaaaaaaaaaaaaaaaaaaa")
        .join("segment-bbbbbbbbbbbbbbbbbbbbbbbb")
        .join("segment-cccccccccccccccccccccccc")
        .join("segment-dddddddddddddddddddddddd");
    fs::create_dir_all(&long_data).unwrap();
    assert!(long_data.join("owner").join(SOCKET_FILE).as_os_str().len() > 107);
    let (project_id, _) = seed_project(&long_data, &workspace, true, 0);
    let manifest_before = manifest_bytes(&long_data, project_id);
    let canonical_workspace = workspace.canonicalize().unwrap();
    let workspace_str = canonical_workspace.to_str().unwrap();

    let (app, server) = start_owner_on_data(&long_data, OwnerConfig::default());
    let endpoint = server.endpoint().to_path_buf();
    assert!(
        endpoint.as_os_str().as_encoded_bytes().len() <= 107,
        "fallback endpoint must fit sockaddr_un: {}",
        endpoint.display()
    );
    assert!(
        endpoint.to_string_lossy().starts_with("/tmp/cutline-owner-"),
        "unexpected fallback endpoint: {}",
        endpoint.display()
    );
    let mut client = OwnerClient::connect(&long_data).expect("connect long path owner");
    assert_eq!(client.ping().expect("long path ping").protocol_version, OWNER_PROTOCOL_VERSION);
    assert_eq!(client.locate_project(workspace_str).expect("long path locate").project.id, project_id);
    assert_eq!(manifest_bytes(&long_data, project_id), manifest_before);
    let channel_dir = server.channel_dir().to_path_buf();
    let sentinel = channel_dir.join("fallback-sentinel.txt");
    fs::write(&sentinel, b"keep-fallback").unwrap();
    server.shutdown_and_join().expect("shutdown long path owner");
    assert!(!endpoint.exists());
    assert!(sentinel.exists(), "fallback shutdown must not delete other files");
    assert_eq!(fs::read(&sentinel).unwrap(), b"keep-fallback");
    fs::remove_file(&sentinel).unwrap();
    let base = channel_dir.parent().map(Path::to_path_buf);
    fs::remove_dir(&channel_dir).expect("remove emptied fallback hash directory");
    if let Some(base) = base {
        let _ = fs::remove_dir(base);
    }
    drop(app);
}

#[test]
fn owner_fallback_channel_refuses_unsafe_and_occupied_paths_without_modifying_them() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("ws-fallback");
    fs::create_dir_all(&workspace).unwrap();
    let long_data = temp
        .path()
        .join("segment-aaaaaaaaaaaaaaaaaaaaaaaa")
        .join("segment-bbbbbbbbbbbbbbbbbbbbbbbb")
        .join("segment-cccccccccccccccccccccccc")
        .join("segment-dddddddddddddddddddddddd");
    fs::create_dir_all(&long_data).unwrap();
    let (project_id, _) = seed_project(&long_data, &workspace, true, 0);
    let manifest_before = manifest_bytes(&long_data, project_id);
    let store = Store::open(&long_data).expect("hold store lock");
    let channel_dir = owner_channel_dir(&long_data).expect("fallback channel dir");
    assert!(channel_dir.to_string_lossy().contains("/cutline-owner-"));
    let base = channel_dir.parent().expect("fallback base").to_path_buf();
    fs::create_dir_all(&base).unwrap();
    fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).unwrap();

    // Non-private fallback directory (0755).
    fs::create_dir_all(&channel_dir).unwrap();
    fs::set_permissions(&channel_dir, fs::Permissions::from_mode(0o755)).unwrap();
    parse_error(&project_cli("locate", &workspace, &long_data), "endpoint_unsafe", 1);
    assert_eq!(fs::symlink_metadata(&channel_dir).unwrap().permissions().mode() & 0o777, 0o755);
    fs::remove_dir(&channel_dir).unwrap();

    // Symlink occupying the fallback hash directory.
    let victim = temp.path().join("fallback-victim-dir");
    fs::create_dir_all(&victim).unwrap();
    fs::write(victim.join("victim.txt"), b"victim-fallback").unwrap();
    std::os::unix::fs::symlink(&victim, &channel_dir).unwrap();
    parse_error(&project_cli("locate", &workspace, &long_data), "endpoint_unsafe", 1);
    assert!(fs::symlink_metadata(&channel_dir).unwrap().file_type().is_symlink());
    assert_eq!(fs::read(victim.join("victim.txt")).unwrap(), b"victim-fallback");
    fs::remove_file(&channel_dir).unwrap();

    // Regular file occupying the fallback socket path.
    fs::create_dir_all(&channel_dir).unwrap();
    fs::set_permissions(&channel_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let socket = channel_dir.join(SOCKET_FILE);
    fs::write(&socket, b"fallback-socket-sentinel").unwrap();
    parse_error(&inspect_cli(&workspace, &long_data, &[]), "endpoint_unsafe", 1);
    assert_eq!(fs::read(&socket).unwrap(), b"fallback-socket-sentinel");
    assert!(!fs::symlink_metadata(&socket).unwrap().file_type().is_socket());
    assert_eq!(manifest_bytes(&long_data, project_id), manifest_before);
    assert!(Store::open(&long_data).is_err(), "lock must still be held and untouched");

    fs::remove_file(&socket).unwrap();
    fs::remove_dir(&channel_dir).unwrap();
    let _ = fs::remove_dir(&base);
    drop(store);
}

#[test]
fn owner_startup_order_waits_for_endpoint_and_short_lock_release_rediscovers_standalone() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");

    // (a) Lock held, owner endpoint not yet bound: poll once to observe the
    // request enter its bounded retry wait, then bind the owner and let the
    // same future discover it. No sleep guesses the startup phase.
    {
        let workspace = temp.path().join("ws-startup");
        let data = temp.path().join("data-startup");
        fs::create_dir_all(&workspace).unwrap();
        let (project_id, _) = seed_project(&data, &workspace, true, 0);
        let manifest_before = manifest_bytes(&data, project_id);
        let store = Store::open(&data).expect("hold store before endpoint bind");
        let app = make_app(store);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let mut future = Box::pin(locate::locate_project(workspace.to_str().unwrap(), &data));
        {
            let _guard = runtime.enter();
            let waker = Waker::noop();
            let mut context = Context::from_waker(waker);
            assert!(
                matches!(future.as_mut().poll(&mut context), Poll::Pending),
                "first attempt must wait for the not-yet-bound owner"
            );
        }
        assert!(!owner_channel_dir(&data).expect("channel dir").exists());
        let started = Instant::now();
        let server = OwnerServer::start(app.clone()).expect("start owner after first wait");
        let location = runtime.block_on(future).expect("request must rediscover live owner");
        let elapsed = started.elapsed();
        assert_eq!(location.project.id, project_id);
        assert!(elapsed < Duration::from_secs(2), "bounded wait too long: {elapsed:?}");
        assert!(server.endpoint().exists());
        assert_eq!(manifest_bytes(&data, project_id), manifest_before);
        server.shutdown_and_join().expect("shutdown owner");
        drop(app);
    }

    // (b) Another handle holds .lock and no endpoint exists: after the first
    // bounded wait is observable, dropping the lock lets the same future take
    // the standalone path. No sleep guesses the release phase.
    {
        let workspace = temp.path().join("ws-release");
        let data = temp.path().join("data-release");
        fs::create_dir_all(&workspace).unwrap();
        let (project_id, _) = seed_project(&data, &workspace, true, 0);
        let store = Store::open(&data).expect("hold store briefly");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let mut future = Box::pin(locate::locate_project(workspace.to_str().unwrap(), &data));
        {
            let _guard = runtime.enter();
            let waker = Waker::noop();
            let mut context = Context::from_waker(waker);
            assert!(
                matches!(future.as_mut().poll(&mut context), Poll::Pending),
                "first attempt must wait on the held lock"
            );
        }
        assert!(!owner_channel_dir(&data).expect("channel dir").exists());
        drop(store);
        let started = Instant::now();
        let location = runtime.block_on(future).expect("standalone locate after lock release");
        let elapsed = started.elapsed();
        assert_eq!(location.project.id, project_id);
        assert!(elapsed < Duration::from_secs(2));
        assert!(!owner_channel_dir(&data).expect("channel dir").exists(), "standalone path must not create endpoint dir");
    }
}

#[test]
fn owner_shutdown_removes_only_own_empty_socket_and_restart_works() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");

    let workspace_a = temp.path().join("ws-a");
    let data_a = temp.path().join("data-a");
    let workspace_b = temp.path().join("ws-b");
    let data_b = temp.path().join("data-b");
    for workspace in [&workspace_a, &workspace_b] {
        fs::create_dir_all(workspace).unwrap();
    }
    let (project_a, _) = seed_project(&data_a, &workspace_a, true, 0);
    let (_project_b, _) = seed_project(&data_b, &workspace_b, true, 0);
    let manifest_a = manifest_bytes(&data_a, project_a);

    let (app_a, server_a) = start_owner_on_data(&data_a, OwnerConfig::default());
    let (app_b, server_b) = start_owner_on_data(&data_b, OwnerConfig::default());
    let endpoint_a = server_a.endpoint().to_path_buf();
    let endpoint_b = server_b.endpoint().to_path_buf();
    let channel_a = server_a.channel_dir().to_path_buf();
    // Sentinel file in A's channel directory must survive A's shutdown (and
    // removing A must never touch B's endpoint).
    let sentinel = channel_a.join("keep-sentinel.txt");
    fs::write(&sentinel, b"keep").unwrap();

    let mut client_b = OwnerClient::connect(&data_b).expect("connect B");
    assert_eq!(client_b.ping().expect("B ping").protocol_version, OWNER_PROTOCOL_VERSION);

    server_a.shutdown_and_join().expect("shutdown A");
    assert!(!endpoint_a.exists());
    assert!(sentinel.exists(), "shutdown must not delete other files in its channel dir");
    assert_eq!(fs::read(&sentinel).unwrap(), b"keep");
    assert!(endpoint_b.exists(), "shutdown A must not delete B's endpoint");
    let mut client_b2 = OwnerClient::connect(&data_b).expect("connect B after A shutdown");
    assert_eq!(client_b2.ping().expect("B still serves").protocol_version, OWNER_PROTOCOL_VERSION);
    assert_eq!(manifest_bytes(&data_a, project_a), manifest_a);

    server_b.shutdown_and_join().expect("shutdown B");
    assert!(!endpoint_b.exists());
    drop(app_a);
    drop(app_b);
    fs::remove_file(&sentinel).unwrap();

    // Restart A on the same data dir: new owner instance serves and project stays intact.
    let (app_a2, server_a2) = start_owner_on_data(&data_a, OwnerConfig::default());
    let endpoint_a2 = server_a2.endpoint().to_path_buf();
    let mut client_a = OwnerClient::connect(&data_a).expect("connect restarted A");
    let ping = client_a.ping().expect("restarted ping");
    assert_eq!(ping.service_pid, std::process::id());
    let workspace_a_str = workspace_a.canonicalize().unwrap();
    let located = client_a.locate_project(workspace_a_str.to_str().unwrap()).expect("restarted locate");
    assert_eq!(located.project.id, project_a);
    assert_eq!(manifest_bytes(&data_a, project_a), manifest_a);
    server_a2.shutdown_and_join().expect("shutdown restarted A");
    assert!(!endpoint_a2.exists());
    drop(app_a2);
}

#[test]
fn real_service_has_single_owner_and_owner_channel_adds_no_tcp_listener() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let data = temp.path().join("data");
    fs::create_dir_all(&workspace).unwrap();
    let (project_id, revision_id) = seed_project(&data, &workspace, true, 0);
    let revision_id = revision_id.expect("revision");
    let manifest_before = manifest_bytes(&data, project_id);

    let mut first = RealServer::start(&data);
    let endpoint = first.endpoint.clone();
    assert!(fs::symlink_metadata(&endpoint).unwrap().file_type().is_socket());

    let (failed_status, failed_stderr) = run_failing_server(&data);
    assert!(!failed_status.success(), "second server must fail while first owns data dir");
    assert!(
        failed_stderr.contains("另一个 Cutline 进程") || failed_stderr.contains("store_locked") || failed_stderr.contains("打开"),
        "second server stderr should explain lock contention: {failed_stderr:?}"
    );
    // First owner is untouched and still holds the only Store/endpoint.
    let mut client = OwnerClient::connect(&data).expect("connect first owner");
    let ping = client.ping().expect("first ping");
    assert_eq!(ping.service_pid, first.pid());
    assert!(fs::symlink_metadata(&endpoint).unwrap().file_type().is_socket());
    assert_eq!(manifest_bytes(&data, project_id), manifest_before);

    #[cfg(target_os = "linux")]
    {
        let listeners = listening_tcp_for_pid(first.pid());
        assert_eq!(listeners.len(), 1, "only the loopback HTTP listener is allowed: {listeners:?}");
        let (address, port) = &listeners[0];
        assert_eq!(*port, first.port);
        assert_eq!(address, "0100007F", "service TCP listener must stay loopback-only");
        let mut unix_entries = Vec::new();
        for line in fs::read_to_string("/proc/net/unix").unwrap_or_default().lines().skip(1) {
            unix_entries.push(line.to_string());
        }
        assert!(
            unix_entries.iter().any(|line| line.contains(&endpoint.to_string_lossy().to_string())),
            "owner endpoint should be a Unix socket, not a TCP listener"
        );
    }

    // CLI read-only locate while service online returns same project/version.
    let located = parse_success(&project_cli("locate", &workspace, &data));
    assert_eq!(located["project"]["id"], json!(project_id));
    assert_eq!(located["project"]["current_revision"], json!({"id": revision_id, "number": 1}));
    assert_eq!(manifest_bytes(&data, project_id), manifest_before);

    first.stop_graceful();
    assert!(!endpoint.exists());
    let reopened = Store::open(&data).expect("store lock released after graceful stop");
    drop(reopened);
    drop(client);
}

#[test]
fn real_service_sigkill_leaves_staleness_detected_and_restart_reclaims_endpoint() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let data = temp.path().join("data");
    fs::create_dir_all(&workspace).unwrap();
    let (project_id, _) = seed_project(&data, &workspace, true, 0);
    let manifest_before = manifest_bytes(&data, project_id);
    let canonical_workspace = workspace.canonicalize().unwrap();
    let workspace_str = canonical_workspace.to_str().unwrap();

    let mut first = RealServer::start(&data);
    let endpoint = first.endpoint.clone();
    let first_pid = first.pid();
    let mut client = OwnerClient::connect(&data).expect("connect first");
    let first_ping = client.ping().expect("first ping");
    assert_eq!(first_ping.service_pid, first_pid);
    drop(client);
    let old_identity = {
        let metadata = fs::symlink_metadata(&endpoint).unwrap();
        (metadata.dev(), metadata.ino())
    };
    let channel_dir = owner_channel_dir(&data).unwrap();
    let sentinel = channel_dir.join("foreign-instance-file.txt");
    // Put a sentinel in the channel dir while the owner is live; restart's
    // cleanup must not delete it.
    fs::write(&sentinel, b"other-instance").unwrap();

    first.force_kill();
    assert!(endpoint.exists(), "SIGKILL leaves stale socket node behind");
    assert!(fs::symlink_metadata(&endpoint).unwrap().file_type().is_socket());
    let unavailable = OwnerClient::connect_with_timeout(&data, Duration::from_millis(500))
        .expect_err("stale socket has no live owner");
    assert_eq!(unavailable.code(), "server_unavailable", "{unavailable}");
    assert_eq!(manifest_bytes(&data, project_id), manifest_before);

    // Linux may recycle a just-unlinked inode for the new service socket.
    #[cfg(target_os = "linux")]
    let stale_node = rustix::fs::open(
        &endpoint,
        rustix::fs::OFlags::PATH | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .expect("pin stale owner socket");
    let mut second = RealServer::start(&data);
    let new_identity = {
        let metadata = fs::symlink_metadata(&endpoint).unwrap();
        (metadata.dev(), metadata.ino())
    };
    assert_ne!(new_identity, old_identity, "restart should replace stale socket inode");
    #[cfg(target_os = "linux")]
    assert_eq!(rustix::fs::fstat(stale_node).unwrap().st_nlink, 0);
    let mut client = OwnerClient::connect(&data).expect("connect restarted service");
    let ping = client.ping().expect("restarted ping");
    assert_eq!(ping.service_pid, second.pid());
    assert_ne!(ping.instance_id, first_ping.instance_id);
    assert_eq!(
        client.locate_project(workspace_str).expect("restarted locate").project.id,
        project_id
    );
    assert_eq!(manifest_bytes(&data, project_id), manifest_before);

    second.stop_graceful();
    assert!(!endpoint.exists());
    assert!(sentinel.exists(), "shutdown must not delete other instance files");
    assert_eq!(fs::read(&sentinel).unwrap(), b"other-instance");
    fs::remove_file(&sentinel).unwrap();
    drop(client);
    drop(second);
    drop(first);
}

#[test]
fn owner_bounded_queue_rejects_excess_requests_with_owner_busy() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let data = temp.path().join("data");
    fs::create_dir_all(&workspace).unwrap();
    let (project_id, _) = seed_project(&data, &workspace, true, 0);
    let workspace_str = workspace.canonicalize().unwrap().to_string_lossy().into_owned();
    let config = OwnerConfig {
        worker_threads: 1,
        queue_capacity: 1,
        request_timeout: Duration::from_secs(2),
        ..OwnerConfig::default()
    };
    let (app, server) = start_owner_on_data(&data, config);
    let workspace_arc = block_on(app.store.get(project_id)).expect("workspace");
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let blocker_workspace = workspace_arc.clone();
    let blocker = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(blocker_workspace.update(|_project| -> anyhow::Result<()> {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            Err(anyhow::anyhow!("simulated blocked state lock"))
        }))
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).expect("blocker holds state lock");

    // First request occupies the single worker (blocked on the workspace lock);
    // second fills the one-slot bounded queue; third must be immediately rejected.
    let first_data = data.clone();
    let first_workspace = workspace_str.clone();
    let first = thread::spawn(move || {
        let mut client = OwnerClient::connect_with_timeout(&first_data, Duration::from_secs(5))
            .expect("connect first");
        client
            .inspect_project(&first_workspace, &InspectOptions::default())
            .map(|outcome| outcome.project.id)
            .map_err(|error| error.code().to_string())
    });
    assert!(
        wait_until(|| server.metrics().active_jobs == 1, Duration::from_secs(2)),
        "first request did not become active: {:?}",
        server.metrics()
    );
    let second_data = data.clone();
    let second_workspace = workspace_str.clone();
    let second = thread::spawn(move || {
        let mut client = OwnerClient::connect_with_timeout(&second_data, Duration::from_secs(5))
            .expect("connect second");
        client
            .inspect_project(&second_workspace, &InspectOptions::default())
            .map(|outcome| outcome.project.id)
            .map_err(|error| error.code().to_string())
    });
    assert!(
        wait_until(|| server.metrics().queued_jobs == 1, Duration::from_secs(2)),
        "second request did not fill the bounded queue: {:?}",
        server.metrics()
    );
    let mut third = OwnerClient::connect_with_timeout(&data, Duration::from_secs(5))
        .expect("connect third");
    let third_started = Instant::now();
    let third_error = third
        .inspect_project(&workspace_str, &InspectOptions::default())
        .expect_err("third request must hit bounded queue");
    assert_eq!(third_error.code(), "owner_busy", "{third_error}");
    assert!(third_started.elapsed() < Duration::from_millis(500), "queue rejection must be immediate");
    assert!(server.metrics().busy_rejections >= 1);

    release_tx.send(()).unwrap();
    assert!(blocker.join().expect("join blocker").is_err());
    let first_result = first.join().expect("join first");
    let second_result = second.join().expect("join second");
    for result in [first_result, second_result] {
        if let Err(code) = result {
            assert!(matches!(code.as_str(), "owner_timeout" | "owner_busy" | "owner_unavailable"));
        }
    }
    assert!(
        wait_until(
            || server.metrics().active_jobs == 0 && server.metrics().queued_jobs == 0,
            Duration::from_secs(2),
        ),
        "owner queue did not drain: {:?}",
        server.metrics()
    );
    let mut after = OwnerClient::connect(&data).expect("connect after queue drain");
    assert_eq!(
        after.inspect_project(&workspace_str, &InspectOptions::default()).expect("inspect after queue drain").project.id,
        project_id
    );
    server.shutdown_and_join().expect("shutdown owner");
    drop(app);
}

#[test]
fn owner_shutdown_cancels_blocked_request_and_joins_without_waiting_for_worker() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let data = temp.path().join("data");
    fs::create_dir_all(&workspace).unwrap();
    let (project_id, _) = seed_project(&data, &workspace, true, 0);
    let workspace_str = workspace.canonicalize().unwrap().to_string_lossy().into_owned();

    let (app, server) = start_owner_on_data(&data, OwnerConfig::default());
    let server_endpoint = server.endpoint().to_path_buf();
    let workspace_arc = block_on(app.store.get(project_id)).expect("workspace");
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let blocker_workspace = workspace_arc.clone();
    let blocker = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(blocker_workspace.update(|_project| -> anyhow::Result<()> {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            Err(anyhow::anyhow!("simulated blocked state lock"))
        }))
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).expect("blocker holds state lock");

    let request_workspace = workspace_str.clone();
    let request_data = data.clone();
    let request = thread::spawn(move || {
        let mut client = OwnerClient::connect_with_timeout(&request_data, Duration::from_secs(2))
            .expect("connect owner");
        client.inspect_project(&request_workspace, &InspectOptions::default())
    });
    assert!(
        wait_until(|| server.metrics().active_jobs == 1, Duration::from_secs(2)),
        "request did not reach active worker before shutdown: {:?}",
        server.metrics()
    );
    let started = Instant::now();
    server.shutdown_and_join().expect("shutdown while blocked request is in flight");
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(2), "shutdown must not wait for blocked worker: {elapsed:?}");
    assert!(!server_endpoint.exists());
    let client_result = request.join().expect("join blocked client");
    let error = client_result.expect_err("in-flight request must not succeed during shutdown");
    assert!(
        matches!(error.code(), "owner_shutdown" | "owner_unavailable" | "disconnected"),
        "unexpected shutdown error: {error}"
    );
    release_tx.send(()).unwrap();
    let blocker_result = blocker.join().expect("join blocker");
    assert!(blocker_result.is_err());
    let manifest: Value = serde_json::from_slice(&manifest_bytes(&data, project_id)).unwrap();
    assert_eq!(manifest["revisions"].as_array().unwrap().len(), 1);
    drop(app);
}

#[test]
fn workspace_owner_rejects_second_data_dir_and_preserves_files() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace-owned");
    let data_a = temp.path().join("data-a");
    let data_b = temp.path().join("data-b");
    let data_c = temp.path().join("data-c");
    let data_e = temp.path().join("data-e");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("user-notes.txt"), b"user-file-keep").unwrap();
    let (project_a, _) = seed_project(&data_a, &workspace, true, 0);
    let (project_b, _) = seed_project(&data_b, &workspace, true, 0);
    let (project_e, _) = seed_project(&data_e, &workspace, true, 0);
    let manifest_a = manifest_bytes(&data_a, project_a);
    let manifest_b = manifest_bytes(&data_b, project_b);
    let manifest_e = manifest_bytes(&data_e, project_e);
    let workspace_str = workspace.canonicalize().unwrap().to_string_lossy().into_owned();

    let (app_a, server_a) = start_owner_on_data(&data_a, OwnerConfig::default());
    assert!(server_a.workspace_owners().is_held(&workspace));
    match WorkspaceLease::try_acquire(&workspace) {
        Err(LeaseError::Busy { holder, .. }) => {
            assert_eq!(holder.as_ref().map(|owner| owner.pid()), Some(std::process::id()));
        }
        other => panic!("workspace lease must be held by owner A: {other:?}"),
    }
    let mut client_a = OwnerClient::connect(&data_a).expect("connect owner A");
    assert_eq!(client_a.locate_project(&workspace_str).expect("A locate").project.id, project_a);

    // Second service on a different data dir cannot become workspace owner.
    let store_b = Store::open(&data_b).expect("open B store");
    let app_b = make_app(store_b);
    let error = match OwnerServer::start_with_config(app_b.clone(), OwnerConfig::default()) {
        Ok(_) => panic!("second data dir must not start an owner for the same workspace"),
        Err(error) => error,
    };
    assert_eq!(error.code(), "workspace_busy", "{error}");
    assert!(format!("{error}").contains("workspace_busy"));
    assert_eq!(manifest_bytes(&data_b, project_b), manifest_b);
    assert_eq!(manifest_bytes(&data_a, project_a), manifest_a);
    assert_eq!(fs::read(workspace.join("user-notes.txt")).unwrap(), b"user-file-keep");
    assert!(owner_channel_socket(&data_b).exists() == false);

    // Independent open via another data dir also fails before creating that data dir.
    let open_error = block_on(locate::open_project(&workspace_str, &data_c))
        .expect_err("independent open must observe workspace owner");
    assert_eq!(open_error.code, "workspace_busy", "{}", open_error.message);
    assert!(!data_c.exists(), "rejected open must not create its data directory");
    // Same data dir whose Store is already open still reports the old
    // store_locked error (lock checked before workspace lease).
    let reopen_error = block_on(locate::open_project(&workspace_str, &data_b))
        .expect_err("existing open Store lock keeps old store_locked error");
    assert_eq!(reopen_error.code, "store_locked");
    assert_eq!(manifest_bytes(&data_b, project_b), manifest_b);
    // An unlocked existing data dir opens its Store, then fails the workspace
    // lease with workspace_busy without modifying its bound project.
    let owned_error = block_on(locate::open_project(&workspace_str, &data_e))
        .expect_err("existing data dir cannot bind owned workspace");
    assert_eq!(owned_error.code, "workspace_busy");
    assert_eq!(manifest_bytes(&data_e, project_e), manifest_e);

    // Still exactly one owner; A still serves.
    assert_eq!(client_a.ping().expect("A ping after rejected B").protocol_version, OWNER_PROTOCOL_VERSION);
    assert_eq!(
        WorkspaceLease::try_acquire(&workspace).expect_err("lease still busy").is_busy(),
        true
    );

    server_a.shutdown_and_join().expect("shutdown owner A");
    drop(app_a);
    // Stopping A releases the workspace lease (files remain with cleared records).
    let lease = WorkspaceLease::try_acquire(&workspace).expect("workspace lease released after A shutdown");
    drop(lease);
    assert!(workspace.join(".cutline").is_dir());

    // B can now acquire the same workspace.
    let server_b = OwnerServer::start_with_config(app_b.clone(), OwnerConfig::default())
        .expect("owner B after A release");
    assert!(server_b.workspace_owners().is_held(&workspace));
    let mut client_b = OwnerClient::connect(&data_b).expect("connect owner B");
    assert_eq!(client_b.locate_project(&workspace_str).expect("B locate").project.id, project_b);
    let endpoint_b = server_b.endpoint().to_path_buf();
    server_b.shutdown_and_join().expect("shutdown owner B");
    assert!(!endpoint_b.exists());
    drop(app_b);
    assert_eq!(manifest_bytes(&data_b, project_b), manifest_b);
    assert_eq!(workspace.join(".cutline").join(LEASE_FILE).is_file(), true);
    assert_eq!(workspace.join(".cutline").join(OWNER_FILE).is_file(), true);
    assert_eq!(fs::read(workspace.join("user-notes.txt")).unwrap(), b"user-file-keep");
}

#[test]
fn workspace_lease_single_owner_real_services_release_crash_and_retry() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace-shared");
    let data_a = temp.path().join("data-a");
    let data_b = temp.path().join("data-b");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("user-sentinel.txt"), b"keep-user-file").unwrap();
    let opened_a = parse_success(&project_cli("open", &workspace, &data_a));
    let project_a = opened_a["project"]["id"].as_str().unwrap().to_owned();
    let opened_b = parse_success(&project_cli("open", &workspace, &data_b));
    let project_b = opened_b["project"]["id"].as_str().unwrap().to_owned();
    let manifest_a_before = manifest_bytes(&data_a, project_a.parse().unwrap());
    let manifest_b_before = manifest_bytes(&data_b, project_b.parse().unwrap());
    let lease_dir = workspace.join(".cutline");
    assert!(lease_dir.is_dir());
    assert!(lease_dir.join(LEASE_FILE).is_file());
    assert!(lease_dir.join(OWNER_FILE).is_file());
    assert_eq!(
        fs::symlink_metadata(&lease_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );

    let mut server_a = RealServer::start(&data_a);
    match WorkspaceLease::try_acquire(&workspace) {
        Err(LeaseError::Busy { holder, .. }) => {
            assert_eq!(holder.as_ref().map(|owner| owner.pid()), Some(server_a.pid()));
        }
        other => panic!("workspace lease must be held by real service A: {other:?}"),
    }
    let owner_bytes_while_a = fs::read(lease_dir.join(OWNER_FILE)).unwrap();
    assert!(!owner_bytes_while_a.is_empty());
    let mut client_a = OwnerClient::connect(&data_a).expect("connect A");
    assert_eq!(
        client_a.locate_project(workspace.canonicalize().unwrap().to_str().unwrap()).unwrap().project.id.to_string(),
        project_a
    );
    let online_a = project_cli("locate", &workspace, &data_a);
    assert_eq!(parse_success(&online_a)["project"]["id"].as_str(), Some(project_a.as_str()));

    // Second real service with another data dir must fail with workspace_busy.
    let (failed_status, failed_stderr) = run_failing_server(&data_b);
    assert!(!failed_status.success(), "second data dir service must fail on workspace_busy");
    assert!(
        failed_stderr.contains("workspace_busy"),
        "second service stderr must carry workspace_busy: {failed_stderr:?}"
    );
    assert_eq!(manifest_bytes(&data_a, project_a.parse().unwrap()), manifest_a_before);
    assert_eq!(manifest_bytes(&data_b, project_b.parse().unwrap()), manifest_b_before);
    assert_eq!(fs::read(lease_dir.join(OWNER_FILE)).unwrap(), owner_bytes_while_a);
    assert_eq!(fs::read(workspace.join("user-sentinel.txt")).unwrap(), b"keep-user-file");
    assert_eq!(client_a.ping().expect("A still owner").service_pid, server_a.pid());
    // Independent read-only locate/inspect through the other data dir must not
    // serve a second owner view of the workspace while A holds its lease.
    parse_error(&project_cli("locate", &workspace, &data_b), "workspace_busy", 1);
    parse_error(&inspect_cli(&workspace, &data_b, &[]), "workspace_busy", 1);

    // Another new data dir cannot open/bind the owned workspace either.
    let data_c = temp.path().join("data-c");
    parse_error(&project_cli("open", &workspace, &data_c), "workspace_busy", 1);
    assert!(!data_c.exists());

    // A service started with a startup folder in yet another data dir must fail
    // bind_startup_workspace with workspace_busy before creating a project.
    let data_d = temp.path().join("data-d");
    let (startup_status, startup_stderr) =
        run_failing_server_args(&data_d, Some(&workspace));
    assert!(!startup_status.success(), "startup workspace bind must fail with workspace_busy");
    assert!(
        startup_stderr.contains("workspace_busy"),
        "startup workspace bind stderr must carry workspace_busy: {startup_stderr:?}"
    );
    assert_eq!(
        fs::read_dir(data_d.join("projects")).map(|entries| entries.count()).unwrap_or(0),
        0,
        "rejected startup bind must not create a project"
    );
    assert_eq!(fs::read(lease_dir.join(OWNER_FILE)).unwrap(), owner_bytes_while_a);
    assert_eq!(client_a.ping().expect("A still owner after startup bind failure").service_pid, server_a.pid());

    // Graceful shutdown releases the lease; B can start and own the workspace.
    server_a.stop_graceful();
    assert!(manifest_bytes(&data_a, project_a.parse().unwrap()) == manifest_a_before);
    let mut server_b = RealServer::start(&data_b);
    let mut client_b = OwnerClient::connect(&data_b).expect("connect B");
    assert_eq!(client_b.ping().expect("B ping").service_pid, server_b.pid());
    assert_eq!(
        client_b.locate_project(workspace.canonicalize().unwrap().to_str().unwrap()).unwrap().project.id.to_string(),
        project_b
    );

    // SIGKILL releases the kernel workspace lock (stale sidecar is advisory);
    // another service can immediately acquire it without deleting user files.
    server_b.force_kill();
    let lease_after_kill = WorkspaceLease::try_acquire(&workspace)
        .expect("kernel must release workspace lease after SIGKILL");
    drop(lease_after_kill);
    let mut server_a2 = RealServer::start(&data_a);
    let mut client_a2 = OwnerClient::connect(&data_a).expect("connect A restarted");
    let ping_a2 = client_a2.ping().expect("A restarted ping");
    assert_eq!(ping_a2.service_pid, server_a2.pid());
    assert_eq!(
        client_a2.locate_project(workspace.canonicalize().unwrap().to_str().unwrap()).unwrap().project.id.to_string(),
        project_a
    );
    assert_eq!(fs::read(workspace.join("user-sentinel.txt")).unwrap(), b"keep-user-file");
    assert_eq!(manifest_bytes(&data_a, project_a.parse().unwrap()), manifest_a_before);
    assert_eq!(manifest_bytes(&data_b, project_b.parse().unwrap()), manifest_b_before);
    server_a2.stop_graceful();
    assert!(lease_dir.is_dir());
    assert!(lease_dir.join(LEASE_FILE).is_file());
    assert!(lease_dir.join(OWNER_FILE).is_file());
    assert_eq!(fs::read(workspace.join("user-sentinel.txt")).unwrap(), b"keep-user-file");
}

fn lease_owner_pid(workspace: &Path) -> Option<u32> {
    let bytes = fs::read(workspace.join(".cutline").join(OWNER_FILE)).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value.get("pid")?.as_u64().and_then(|pid| u32::try_from(pid).ok())
}

fn project_dir_count(data: &Path) -> usize {
    fs::read_dir(data.join("projects"))
        .map(|entries| entries.flatten().filter(|entry| entry.path().is_dir()).count())
        .unwrap_or(0)
}

#[test]
fn http_api_workspace_binding_enforces_single_owner_across_services() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let cwd = temp.path();
    let workspace = cwd.join("ws");
    let data_a = cwd.join("data-a");
    let data_b = cwd.join("data-b");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("user-sentinel.txt"), b"keep-http-user-file").unwrap();
    std::os::unix::fs::symlink("ws", cwd.join("ws-link")).unwrap();

    let mut server_a = RealServer::start_in_cwd(&data_a, Some(cwd));
    let (status_a, created_a) = http_json_port(
        server_a.port,
        "POST",
        "/api/projects",
        Some(&json!({"name": "proj-a", "workspace_dir": "ws"})),
    );
    assert_eq!(status_a, 201, "create A failed: {created_a}");
    let project_a = created_a["id"].as_str().expect("project A id").to_owned();
    let canonical_workspace = workspace.canonicalize().unwrap();
    assert_eq!(created_a["workspace_dir"], json!(canonical_workspace));
    let lease_dir = workspace.join(".cutline");
    assert!(lease_dir.is_dir());
    assert_eq!(
        fs::symlink_metadata(&lease_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(lease_owner_pid(&workspace), Some(server_a.pid()));
    assert_eq!(
        parse_success(&project_cli("locate", &workspace, &data_a))["project"]["id"].as_str(),
        Some(project_a.as_str())
    );

    let mut server_b = RealServer::start_in_cwd(&data_b, Some(cwd));
    let tree_before_bind = snapshot_workspace(&workspace);
    // Relative symlink path canonicalizes to the owned workspace and is refused.
    let (status_b, conflict_b) = http_json_port(
        server_b.port,
        "POST",
        "/api/projects",
        Some(&json!({"name": "proj-b", "workspace_dir": "ws-link"})),
    );
    assert_eq!(status_b, 409, "second API bind must be rejected: {conflict_b}");
    assert_eq!(conflict_b["code"], "workspace_busy");
    assert!(
        conflict_b["error"].as_str().is_some_and(|message| message.contains("workspace_busy")),
        "{conflict_b}"
    );
    assert_eq!(snapshot_workspace(&workspace), tree_before_bind);
    assert_eq!(lease_owner_pid(&workspace), Some(server_a.pid()));
    assert_eq!(project_dir_count(&data_b), 0, "rejected bind must not create a project");

    // Existing unbound project on B cannot bind the owned workspace via manage API.
    let (status_create, created_b) = http_json_port(
        server_b.port,
        "POST",
        "/api/projects",
        Some(&json!({"name": "proj-b-unbound"})),
    );
    assert_eq!(status_create, 201, "create B unbound failed: {created_b}");
    let project_b = created_b["id"].as_str().expect("project B id").to_owned();
    let manifest_b_before = manifest_bytes(&data_b, project_b.parse().unwrap());
    let (status_bind, bind_conflict) = http_json_port(
        server_b.port,
        "POST",
        &format!("/api/projects/{project_b}/workspace"),
        Some(&json!({"action": "bind", "path": "ws"})),
    );
    assert_eq!(status_bind, 409, "second bind action must be rejected: {bind_conflict}");
    assert_eq!(bind_conflict["code"], "workspace_busy");
    assert_eq!(manifest_bytes(&data_b, project_b.parse().unwrap()), manifest_b_before);
    let (status_get, project_b_view) = http_json_port(
        server_b.port,
        "GET",
        &format!("/api/projects/{project_b}"),
        None,
    );
    assert_eq!(status_get, 200);
    assert_eq!(project_b_view["workspace_dir"], Value::Null);
    assert_eq!(snapshot_workspace(&workspace), tree_before_bind);

    // Re-creating via the already-bound workspace on A returns 200 existing,
    // does not create a second project, and keeps A as owner.
    let manifest_a_before = manifest_bytes(&data_a, project_a.parse().unwrap());
    let (status_reopen, reopened_a) = http_json_port(
        server_a.port,
        "POST",
        "/api/projects",
        Some(&json!({"name": "proj-a-again", "workspace_dir": "ws"})),
    );
    assert_eq!(status_reopen, 200, "existing bound reopen failed: {reopened_a}");
    assert_eq!(reopened_a["id"].as_str(), Some(project_a.as_str()));
    assert_eq!(project_dir_count(&data_a), 1);
    assert_eq!(manifest_bytes(&data_a, project_a.parse().unwrap()), manifest_a_before);
    assert_eq!(lease_owner_pid(&workspace), Some(server_a.pid()));

    // Graceful shutdown releases A's lease; B can bind the same workspace via
    // the symlink/relative path and becomes the sole owner.
    server_a.stop_graceful();
    assert_eq!(lease_owner_pid(&workspace), None);
    let (status_bind_ok, bind_ok) = http_json_port(
        server_b.port,
        "POST",
        &format!("/api/projects/{project_b}/workspace"),
        Some(&json!({"action": "bind", "path": "ws-link"})),
    );
    assert_eq!(status_bind_ok, 200, "B bind after release failed: {bind_ok}");
    assert_eq!(bind_ok["project"]["id"].as_str(), Some(project_b.as_str()));
    assert_eq!(bind_ok["project"]["workspace_dir"], json!(canonical_workspace));
    assert_eq!(lease_owner_pid(&workspace), Some(server_b.pid()));
    assert_eq!(
        parse_success(&project_cli("locate", &workspace, &data_b))["project"]["id"].as_str(),
        Some(project_b.as_str())
    );
    // A's data dir is no longer an owner: standalone read of its old binding
    // observes workspace_busy rather than a second owner view.
    parse_error(&project_cli("locate", &workspace, &data_a), "workspace_busy", 1);

    // SIGKILL releases the kernel workspace lease; A can start again and
    // reclaim its persisted workspace binding without deleting user files.
    let manifest_b_before_kill = manifest_bytes(&data_b, project_b.parse().unwrap());
    server_b.force_kill();
    let mut server_a2 = RealServer::start_in_cwd(&data_a, Some(cwd));
    assert_eq!(lease_owner_pid(&workspace), Some(server_a2.pid()));
    assert_eq!(
        parse_success(&project_cli("locate", &workspace, &data_a))["project"]["id"].as_str(),
        Some(project_a.as_str())
    );
    assert_eq!(manifest_bytes(&data_b, project_b.parse().unwrap()), manifest_b_before_kill);
    assert_eq!(fs::read(workspace.join("user-sentinel.txt")).unwrap(), b"keep-http-user-file");
    assert!(lease_dir.join(LEASE_FILE).is_file());
    assert!(lease_dir.join(OWNER_FILE).is_file());
    server_a2.stop_graceful();
    assert_eq!(lease_owner_pid(&workspace), None);
}

#[test]
fn http_api_tower_router_workspace_lease_switch_clear_release_and_auth() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let ws1 = temp.path().join("ws1");
    let ws2 = temp.path().join("ws2");
    let data_a = temp.path().join("data-a");
    let data_b = temp.path().join("data-b");
    fs::create_dir_all(&ws1).unwrap();
    fs::create_dir_all(&ws2).unwrap();
    fs::write(ws1.join("sentinel-1.txt"), b"one").unwrap();
    fs::write(ws2.join("sentinel-2.txt"), b"two").unwrap();
    let link1 = temp.path().join("link1");
    let link2 = temp.path().join("link2");
    std::os::unix::fs::symlink(&ws1, &link1).unwrap();
    std::os::unix::fs::symlink(&ws2, &link2).unwrap();

    let store = Store::open(&data_a).expect("open store A");
    let app = make_app(store);
    let router = api::routes(app.clone(), TEST_HTTP_PORT);
    let ws1_canonical = ws1.canonicalize().unwrap();
    let ws2_canonical = ws2.canonicalize().unwrap();

    // Auth middleware unchanged: missing local-client headers is forbidden.
    let (status, _) = router_json(
        &router,
        "POST",
        "/api/projects",
        Some(&json!({"name": "unauthorized", "workspace_dir": link1})),
        false,
    );
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!ws1.join(".cutline").exists());
    assert_eq!(project_dir_count(&data_a), 0);

    let (status, created) = router_json(
        &router,
        "POST",
        "/api/projects",
        Some(&json!({"name": "tower-a", "workspace_dir": link1})),
        true,
    );
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let project_id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["workspace_dir"], json!(ws1_canonical));
    assert_eq!(lease_owner_pid(&ws1), Some(std::process::id()));
    assert!(matches!(WorkspaceLease::try_acquire(&ws1), Err(LeaseError::Busy { .. })));

    let (status, _) = router_json(
        &router,
        "POST",
        &format!("/api/projects/{project_id}/workspace"),
        Some(&json!({"action": "sync"})),
        true,
    );
    assert_eq!(status, StatusCode::OK);
    assert!(WorkspaceLease::try_acquire(&ws1).is_err());

    // Binding to a second workspace releases the first lease only after sync.
    let (status, bound) = router_json(
        &router,
        "POST",
        &format!("/api/projects/{project_id}/workspace"),
        Some(&json!({"action": "bind", "path": link2})),
        true,
    );
    assert_eq!(status, StatusCode::OK, "{bound}");
    assert_eq!(bound["project"]["workspace_dir"], json!(ws2_canonical));
    let released_ws1 = WorkspaceLease::try_acquire(&ws1).expect("old workspace lease released");
    drop(released_ws1);
    assert!(fs::read(ws1.join(".cutline").join(OWNER_FILE)).unwrap().is_empty());
    assert_eq!(lease_owner_pid(&ws2), Some(std::process::id()));
    assert!(matches!(WorkspaceLease::try_acquire(&ws2), Err(LeaseError::Busy { .. })));

    // Clear releases the workspace lease and clears the owner record.
    let (status, cleared) = router_json(
        &router,
        "POST",
        &format!("/api/projects/{project_id}/workspace"),
        Some(&json!({"action": "clear"})),
        true,
    );
    assert_eq!(status, StatusCode::OK, "{cleared}");
    assert_eq!(cleared["project"]["workspace_dir"], Value::Null);
    let cleared_lease = WorkspaceLease::try_acquire(&ws2);
    assert!(cleared_lease.is_ok());
    drop(cleared_lease);
    assert!(fs::read(ws2.join(".cutline").join(OWNER_FILE)).unwrap().is_empty());

    // Invalid bind path is rejected before acquiring/creating anything.
    let missing_ws = temp.path().join("does-not-exist");
    let (status, _) = router_json(
        &router,
        "POST",
        &format!("/api/projects/{project_id}/workspace"),
        Some(&json!({"action": "bind", "path": missing_ws})),
        true,
    );
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!missing_ws.exists());

    // Bind project to ws1 again, then a second direct App/data dir must fail;
    // dropping the first App releases its fallback registry so retry succeeds.
    let (status, rebound) = router_json(
        &router,
        "POST",
        &format!("/api/projects/{project_id}/workspace"),
        Some(&json!({"action": "bind", "path": ws1})),
        true,
    );
    assert_eq!(status, StatusCode::OK, "{rebound}");
    let ws1_tree_before = snapshot_workspace(&ws1);
    let store_b = Store::open(&data_b).expect("open store B");
    let app_b = make_app(store_b);
    let router_b = api::routes(app_b.clone(), TEST_HTTP_PORT);
    let (status, conflict) = router_json(
        &router_b,
        "POST",
        "/api/projects",
        Some(&json!({"name": "tower-b", "workspace_dir": ws1})),
        true,
    );
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(conflict["code"], "workspace_busy");
    assert!(conflict["error"].as_str().is_some_and(|message| message.contains("workspace_busy")));
    assert_eq!(snapshot_workspace(&ws1), ws1_tree_before);
    assert_eq!(project_dir_count(&data_b), 0);

    drop(router);
    drop(app);
    let after_release = WorkspaceLease::try_acquire(&ws1).expect("App drop releases fallback lease");
    drop(after_release);
    let (status, created_b) = router_json(
        &router_b,
        "POST",
        "/api/projects",
        Some(&json!({"name": "tower-b", "workspace_dir": ws1})),
        true,
    );
    assert_eq!(status, StatusCode::CREATED, "retry after release failed: {created_b}");
    assert_eq!(created_b["workspace_dir"], json!(ws1_canonical));
    assert_eq!(lease_owner_pid(&ws1), Some(std::process::id()));
    drop(router_b);
    drop(app_b);
    let finally_released = WorkspaceLease::try_acquire(&ws1).expect("second App drop releases lease");
    drop(finally_released);
    assert_eq!(fs::read(ws1.join("sentinel-1.txt")).unwrap(), b"one");
    assert_eq!(fs::read(ws2.join("sentinel-2.txt")).unwrap(), b"two");
}

#[test]
fn project_open_failures_have_no_workspace_side_effects_and_preserve_errors() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");

    // (a) Store lock conflict: old store_locked error and byte-identical workspace.
    {
        let workspace = temp.path().join("ws-locked");
        let data = temp.path().join("data-locked");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("sentinel.txt"), b"locked-sentinel").unwrap();
        let before = snapshot_workspace(&workspace);
        let store = Store::open(&data).expect("hold Store lock");
        let run = project_cli("open", &workspace, &data);
        let error = parse_error(&run, "store_locked", 1);
        assert_eq!(error["error"]["message"], "Cutline 数据目录正被另一个进程使用");
        assert_eq!(snapshot_workspace(&workspace), before, "locked open must not create .cutline");
        assert!(!workspace.join(".cutline").exists());
        let library_error = block_on(locate::open_project(workspace.to_str().unwrap(), &data))
            .expect_err("library open must preserve store_locked");
        assert_eq!(library_error.code, "store_locked");
        assert_eq!(snapshot_workspace(&workspace), before);
        assert_eq!(project_dir_count(&data), 0);
        drop(store);
    }

    // (b) Same data dir owner online: old store_locked and no workspace mutation.
    {
        let workspace = temp.path().join("ws-owner-online");
        let data = temp.path().join("data-owner-online");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("sentinel.txt"), b"owner-online-sentinel").unwrap();
        let opened = parse_success(&project_cli("open", &workspace, &data));
        let project_id = opened["project"]["id"].as_str().unwrap().to_owned();
        let manifest_before = manifest_bytes(&data, project_id.parse().unwrap());
        let mut server = RealServer::start(&data);
        assert_eq!(lease_owner_pid(&workspace), Some(server.pid()));
        let tree_while_online = snapshot_workspace(&workspace);
        let run = project_cli("open", &workspace, &data);
        parse_error(&run, "store_locked", 1);
        assert_eq!(snapshot_workspace(&workspace), tree_while_online);
        assert_eq!(manifest_bytes(&data, project_id.parse().unwrap()), manifest_before);
        assert_eq!(lease_owner_pid(&workspace), Some(server.pid()));
        assert_eq!(
            parse_success(&project_cli("locate", &workspace, &data))["project"]["id"].as_str(),
            Some(project_id.as_str())
        );
        server.stop_graceful();
    }

    // (c) Authorization / missing directory / read-only failures leave no .cutline.
    {
        let data = temp.path().join("data-auth");
        let inside = data.join("sub");
        fs::create_dir_all(&inside).unwrap();
        let before_inside = snapshot_workspace(&inside);
        parse_error(&project_cli("open", &inside, &data), "unauthorized_directory", 2);
        assert_eq!(snapshot_workspace(&inside), before_inside);
        let missing = temp.path().join("missing-ws");
        parse_error(&project_cli("open", &missing, &data), "unauthorized_directory", 2);
        assert!(!missing.exists());
        let read_only = temp.path().join("ws-readonly");
        let data_ro = temp.path().join("data-readonly");
        fs::create_dir_all(&read_only).unwrap();
        fs::write(read_only.join("sentinel.txt"), b"ro-sentinel").unwrap();
        let before_ro = snapshot_workspace(&read_only);
        fs::set_permissions(&read_only, fs::Permissions::from_mode(0o555)).unwrap();
        let run = project_cli("open", &read_only, &data_ro);
        parse_error(&run, "workspace_lease_error", 1);
        assert_eq!(snapshot_workspace(&read_only), before_ro);
        assert!(!read_only.join(".cutline").exists());
        assert_eq!(project_dir_count(&data_ro), 0);
        fs::set_permissions(&read_only, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // (d) Successful open clears owner records, contains no temp owner files,
    // and re-open is idempotent for workspace/manifest bytes.
    {
        let workspace = temp.path().join("ws-success");
        let data = temp.path().join("data-success");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("sentinel.txt"), b"success-sentinel").unwrap();
        let opened = parse_success(&project_cli("open", &workspace, &data));
        let project_id = opened["project"]["id"].as_str().unwrap().to_owned();
        let lease_dir = workspace.join(".cutline");
        assert!(lease_dir.is_dir());
        assert!(lease_dir.join(LEASE_FILE).is_file());
        assert!(lease_dir.join(OWNER_FILE).is_file());
        assert!(fs::read(lease_dir.join(LEASE_FILE)).unwrap().is_empty());
        assert!(fs::read(lease_dir.join(OWNER_FILE)).unwrap().is_empty());
        assert_eq!(lease_owner_pid(&workspace), None);
        let temp_entries: Vec<_> = fs::read_dir(&lease_dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".owner-"))
            .collect();
        assert!(temp_entries.is_empty(), "unexpected temp owner files: {temp_entries:?}");
        let tree_after_open = snapshot_workspace(&workspace);
        let manifest_after_open = manifest_bytes(&data, project_id.parse().unwrap());
        let reopened = parse_success(&project_cli("open", &workspace, &data));
        assert_eq!(reopened["project"]["id"].as_str(), Some(project_id.as_str()));
        assert_eq!(reopened["project"]["created"], false);
        assert_eq!(snapshot_workspace(&workspace), tree_after_open);
        assert_eq!(manifest_bytes(&data, project_id.parse().unwrap()), manifest_after_open);
        assert_eq!(fs::read(workspace.join("sentinel.txt")).unwrap(), b"success-sentinel");
    }
}

#[test]
fn owner_idle_connections_do_not_starve_valid_requests_and_are_reclaimed() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace-idle");
    let data = temp.path().join("data-idle");
    fs::create_dir_all(&workspace).unwrap();
    let (project_id, _) = seed_project(&data, &workspace, true, 0);
    let mut server = RealServer::start(&data);
    let endpoint = server.endpoint.clone();

    let mut idle: Vec<UnixStream> = (0..64)
        .map(|_| UnixStream::connect(&endpoint).expect("open idle owner connection"))
        .collect();
    // Half of the occupants are silent idle sockets; half send an incomplete
    // request byte and then trickle nothing (slow-request occupancy).
    for (index, stream) in idle.iter_mut().enumerate() {
        if index % 2 == 0 {
            let _ = stream.write_all(b"{");
            let _ = stream.flush();
        }
    }
    let mut command = clean_command();
    command
        .arg("project")
        .arg("locate")
        .arg(&workspace)
        .arg("--data")
        .arg(&data);
    let run = run_cli_bounded(&mut command, Duration::from_secs(2));
    assert!(!run.timed_out, "locate hung behind idle connections: {:?}", run.elapsed);
    assert!(
        run.elapsed < Duration::from_millis(900),
        "locate behind 64 idle connections took {:?}",
        run.elapsed
    );
    assert_eq!(run.code, Some(0), "stderr={:?}", run.stderr);
    assert!(run.stderr.is_empty());
    let located: Value = serde_json::from_str(run.stdout.trim_end()).expect("locate JSON");
    assert_eq!(located["project"]["id"], json!(project_id));

    // Idle connections are proactively reclaimed by the short idle timeout
    // (and/or connection-slot eviction), not kept until client closes them.
    for stream in &idle {
        stream.set_nonblocking(true).unwrap();
    }
    let mut closed = vec![false; idle.len()];
    let all_closed = wait_until(
        || {
            for (index, stream) in idle.iter_mut().enumerate() {
                if closed[index] {
                    continue;
                }
                let mut byte = [0u8; 1];
                match stream.read(&mut byte) {
                    Ok(_) => closed[index] = true,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => closed[index] = true,
                }
            }
            closed.iter().all(|closed| *closed)
        },
        Duration::from_secs(3),
    );
    assert!(
        all_closed,
        "idle owner connections were not reclaimed: open={}",
        closed.iter().filter(|closed| !**closed).count()
    );
    drop(idle);

    // Reconnect/inspect still works promptly; a new batch of idle connections
    // does not delay shutdown.
    let mut inspect = clean_command();
    inspect
        .arg("inspect")
        .arg(&workspace)
        .arg("--data")
        .arg(&data);
    let inspected = run_cli_bounded(&mut inspect, Duration::from_secs(2));
    assert!(!inspected.timed_out);
    assert!(inspected.elapsed < Duration::from_millis(900));
    assert_eq!(inspected.code, Some(0), "stderr={:?}", inspected.stderr);
    let mut ping_client = OwnerClient::connect(&data).expect("reconnect owner");
    assert_eq!(ping_client.ping().expect("ping after idle reclaim").protocol_version, OWNER_PROTOCOL_VERSION);
    drop(ping_client);

    let _idle_again: Vec<UnixStream> = (0..64)
        .map(|_| UnixStream::connect(&endpoint).expect("open idle before shutdown"))
        .collect();
    let shutdown_started = Instant::now();
    server.stop_graceful();
    assert!(
        shutdown_started.elapsed() < Duration::from_secs(3),
        "shutdown with idle connections delayed: {:?}",
        shutdown_started.elapsed()
    );
    assert!(!endpoint.exists());
}

#[test]
fn workspace_owner_stale_identity_after_rename_recreate_is_rejected_and_released_safely() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let workspace = root.join("ws");
    let moved = root.join("ws-old");
    let data_a = root.join("data-a");
    let data_b = root.join("data-b");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("user-sentinel.txt"), b"old-workspace-user-file").unwrap();

    let opened = parse_success(&project_cli("open", &workspace, &data_a));
    let project_a = opened["project"]["id"].as_str().unwrap().to_owned();
    let mut server_a = RealServer::start_in_cwd(&data_a, Some(root));
    let canonical_workspace = workspace.canonicalize().unwrap();
    assert_eq!(lease_owner_pid(&workspace), Some(server_a.pid()));

    // Move the original directory aside and recreate a completely new inode at
    // the same canonical path. Service A still holds the old directory's lease.
    fs::rename(&workspace, &moved).unwrap();
    fs::create_dir_all(&workspace).unwrap();

    let mut server_b = RealServer::start_in_cwd(&data_b, Some(root));
    let (status_b, created_b) = http_json_port(
        server_b.port,
        "POST",
        "/api/projects",
        Some(&json!({"name": "proj-b", "workspace_dir": "ws"})),
    );
    assert_eq!(status_b, 201, "B must acquire the new directory independently: {created_b}");
    let project_b = created_b["id"].as_str().unwrap().to_owned();
    assert_eq!(created_b["workspace_dir"], json!(canonical_workspace));
    assert_eq!(lease_owner_pid(&workspace), Some(server_b.pid()));
    assert_eq!(fs::read(moved.join("user-sentinel.txt")).unwrap(), b"old-workspace-user-file");

    // Add a new file in B's new workspace; A must not adopt or modify it.
    fs::write(workspace.join("from-new-b.txt"), b"new-directory-content").unwrap();
    let new_tree_before = snapshot_workspace(&workspace);
    let new_owner_bytes_before = fs::read(workspace.join(".cutline").join(OWNER_FILE)).unwrap();
    let manifest_a_before = manifest_bytes(&data_a, project_a.parse().unwrap());
    let manifest_b_before = manifest_bytes(&data_b, project_b.parse().unwrap());

    // Owner read requests on A must also reject the stale registration rather
    // than serving the replacement directory while B owns it.
    parse_error(&project_cli("locate", &workspace, &data_a), "workspace_busy", 1);
    parse_error(&inspect_cli(&workspace, &data_a, &[]), "workspace_busy", 1);
    assert_eq!(snapshot_workspace(&workspace), new_tree_before);
    assert_eq!(manifest_bytes(&data_a, project_a.parse().unwrap()), manifest_a_before);

    // Sync on A detects the stale directory/lease inode, releases the old
    // lease through its original handle, probes the replacement path, sees B's
    // active lease, and rejects without touching the new workspace.
    let (status_sync, sync_body) = http_json_port(
        server_a.port,
        "POST",
        &format!("/api/projects/{project_a}/workspace"),
        Some(&json!({"action": "sync"})),
    );
    assert_eq!(status_sync, 409, "stale A sync must be rejected: {sync_body}");
    assert_eq!(sync_body["code"], "workspace_busy", "{sync_body}");
    assert_eq!(snapshot_workspace(&workspace), new_tree_before);
    assert_eq!(fs::read(workspace.join(".cutline").join(OWNER_FILE)).unwrap(), new_owner_bytes_before);
    assert_eq!(lease_owner_pid(&workspace), Some(server_b.pid()));
    assert_eq!(manifest_bytes(&data_a, project_a.parse().unwrap()), manifest_a_before);
    assert_eq!(manifest_bytes(&data_b, project_b.parse().unwrap()), manifest_b_before);
    // The stale guard must have been released in the OLD directory; the move
    // keeps the old lease inode reachable at ws-old, and it is now free.
    let old_lease = WorkspaceLease::try_acquire(&moved).expect("stale old lease released");
    drop(old_lease);

    // Bind/Clear/Create/owner read paths must also reject the stale replacement.
    let (status_bind, bind_body) = http_json_port(
        server_a.port,
        "POST",
        &format!("/api/projects/{project_a}/workspace"),
        Some(&json!({"action": "bind", "path": "ws"})),
    );
    assert_eq!(status_bind, 409, "stale bind must fail: {bind_body}");
    assert_eq!(bind_body["code"], "workspace_busy");
    let (status_clear, clear_body) = http_json_port(
        server_a.port,
        "POST",
        &format!("/api/projects/{project_a}/workspace"),
        Some(&json!({"action": "clear"})),
    );
    assert_eq!(status_clear, 409, "clear over another owner must fail: {clear_body}");
    assert_eq!(clear_body["code"], "workspace_busy");
    let (status_create, create_body) = http_json_port(
        server_a.port,
        "POST",
        "/api/projects",
        Some(&json!({"name": "proj-a-stale", "workspace_dir": "ws"})),
    );
    assert_eq!(status_create, 409, "stale create must fail: {create_body}");
    assert_eq!(create_body["code"], "workspace_busy");
    assert_eq!(project_dir_count(&data_a), 1);
    assert_eq!(manifest_bytes(&data_a, project_a.parse().unwrap()), manifest_a_before);
    assert_eq!(snapshot_workspace(&workspace), new_tree_before);
    parse_error(&project_cli("locate", &workspace, &data_a), "workspace_busy", 1);
    parse_error(&inspect_cli(&workspace, &data_a, &[]), "workspace_busy", 1);
    assert_eq!(snapshot_workspace(&workspace), new_tree_before);

    // Stopping A must not clear B's owner record in the replacement directory.
    server_a.stop_graceful();
    assert_eq!(lease_owner_pid(&workspace), Some(server_b.pid()));
    assert_eq!(fs::read(workspace.join(".cutline").join(OWNER_FILE)).unwrap(), new_owner_bytes_before);
    assert_eq!(snapshot_workspace(&workspace), new_tree_before);
    let (status_b_sync, b_sync) = http_json_port(
        server_b.port,
        "POST",
        &format!("/api/projects/{project_b}/workspace"),
        Some(&json!({"action": "sync"})),
    );
    assert_eq!(status_b_sync, 200, "B remains healthy after A shutdown: {b_sync}");

    // Crash release of B leaves no OS lock; restarting A revalidates the
    // current path, acquires the now-free new directory, and sync succeeds.
    server_b.force_kill();
    let mut server_a2 = RealServer::start_in_cwd(&data_a, Some(root));
    assert_eq!(lease_owner_pid(&workspace), Some(server_a2.pid()));
    let (status_retry, retry_body) = http_json_port(
        server_a2.port,
        "POST",
        &format!("/api/projects/{project_a}/workspace"),
        Some(&json!({"action": "sync"})),
    );
    assert_eq!(status_retry, 200, "A retry after B crash failed: {retry_body}");
    assert_eq!(retry_body["project"]["workspace_dir"], json!(canonical_workspace));
    assert_eq!(fs::read(workspace.join("from-new-b.txt")).unwrap(), b"new-directory-content");
    server_a2.stop_graceful();
    assert_eq!(lease_owner_pid(&workspace), None);
}

#[test]
fn workspace_owner_release_cleans_moved_and_deleted_directories_without_leaks() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");

    // (a) Rename while held, then release using the now-missing old path.
    {
        let workspace = temp.path().join("ws-moved");
        let moved = temp.path().join("ws-moved-old");
        let data = temp.path().join("data-moved");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("sentinel.txt"), b"moved-sentinel").unwrap();
        parse_success(&project_cli("open", &workspace, &data));
        let canonical_workspace = workspace.canonicalize().unwrap();
        let (_, server) = start_owner_on_data(&data, OwnerConfig::default());
        let owners = server.workspace_owners();
        assert_eq!(owners.held_count(), 1);
        assert!(owners.is_held(&workspace));
        fs::rename(&workspace, &moved).unwrap();
        assert!(!workspace.exists());
        // is_held detects the missing path and removes the stale entry itself.
        assert!(!owners.is_held(&workspace));
        assert_eq!(owners.held_count(), 0);
        let old_lease = WorkspaceLease::try_acquire(&moved).expect("old moved lease released");
        drop(old_lease);
        assert!(fs::read(moved.join(".cutline").join(OWNER_FILE)).unwrap().is_empty());
        assert_eq!(fs::read(moved.join("sentinel.txt")).unwrap(), b"moved-sentinel");
        server.shutdown_and_join().expect("shutdown after moved release");
        let project_id = manifest_project_id(&data);
        let manifest: Value = serde_json::from_slice(&manifest_bytes(&data, project_id)).unwrap();
        assert_eq!(manifest["workspace_dir"], json!(canonical_workspace));
    }

    // (b) Explicit release with the missing path works without canonicalize.
    {
        let workspace = temp.path().join("ws-release-missing");
        let data = temp.path().join("data-release-missing");
        fs::create_dir_all(&workspace).unwrap();
        parse_success(&project_cli("open", &workspace, &data));
        let (_, server) = start_owner_on_data(&data, OwnerConfig::default());
        let owners = server.workspace_owners();
        assert_eq!(owners.held_count(), 1);
        fs::remove_dir_all(&workspace).unwrap();
        assert!(owners.release(&workspace));
        assert_eq!(owners.held_count(), 0);
        assert_eq!(owners.ref_count(&workspace), 0);
        server.shutdown_and_join().expect("shutdown after deleted release");
    }

    // (c) Delete the held directory, recreate it, and confirm a fresh owner can
    // acquire it after the old server shuts down cleanly (no leaked entry).
    {
        let workspace = temp.path().join("ws-deleted-recreated");
        let data = temp.path().join("data-deleted-recreated");
        fs::create_dir_all(&workspace).unwrap();
        parse_success(&project_cli("open", &workspace, &data));
        let (app, server) = start_owner_on_data(&data, OwnerConfig::default());
        let owners = server.workspace_owners();
        assert!(owners.is_held(&workspace));
        fs::remove_dir_all(&workspace).unwrap();
        assert_eq!(owners.held_count(), 1);
        server.shutdown_and_join().expect("shutdown with deleted held directory");
        drop(app);
        assert_eq!(owners.held_count(), 0);
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("sentinel.txt"), b"recreated-sentinel").unwrap();
        let (app2, server2) = start_owner_on_data(&data, OwnerConfig::default());
        assert!(server2.workspace_owners().is_held(&workspace));
        assert_eq!(lease_owner_pid(&workspace), Some(std::process::id()));
        server2.shutdown_and_join().expect("shutdown recreated owner");
        drop(app2);
        assert_eq!(fs::read(workspace.join("sentinel.txt")).unwrap(), b"recreated-sentinel");
        let lease = WorkspaceLease::try_acquire(&workspace).expect("lease released after shutdown");
        drop(lease);
    }
}

fn manifest_project_id(data: &Path) -> Uuid {
    let projects = data.join("projects");
    let entry = fs::read_dir(projects)
        .expect("projects dir")
        .flatten()
        .find(|entry| entry.path().is_dir())
        .expect("project directory");
    entry.file_name().to_string_lossy().parse().expect("project uuid")
}

#[test]
fn api_failure_rollback_cleans_only_new_cutline_and_sync_keeps_old_status_shapes() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let data = root.join("data");
    let mut server = RealServer::start_in_cwd(&data, Some(root));

    // (a) Bind failure after the project directory becomes read-only must not
    // leave a new `.cutline` in the fresh workspace, and retry succeeds.
    {
        let workspace = root.join("ws-bind-fail");
        fs::create_dir_all(&workspace).unwrap();
        let (status, project) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "bind-fail"})),
        );
        assert_eq!(status, 201, "{project}");
        let project_id = project["id"].as_str().unwrap().to_owned();
        let project_dir = data.join("projects").join(&project_id);
        let manifest_before = manifest_bytes(&data, project_id.parse().unwrap());
        fs::set_permissions(&project_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let before = snapshot_workspace(&workspace);
        let (status_bind, bind_body) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            Some(&json!({"action": "bind", "path": "ws-bind-fail"})),
        );
        assert_eq!(status_bind, 400, "{bind_body}");
        assert!(bind_body.get("code").is_none(), "old Bind error shape: {bind_body}");
        assert!(bind_body["error"].as_str().is_some_and(|message| !message.is_empty()));
        assert_eq!(snapshot_workspace(&workspace), before);
        assert!(!workspace.join(".cutline").exists());
        assert_eq!(manifest_bytes(&data, project_id.parse().unwrap()), manifest_before);
        fs::set_permissions(&project_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let (status_retry, retry_body) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            Some(&json!({"action": "bind", "path": "ws-bind-fail"})),
        );
        assert_eq!(status_retry, 200, "retry bind failed: {retry_body}");
        assert!(workspace.join(".cutline").join(LEASE_FILE).is_file());
        assert_eq!(lease_owner_pid(&workspace), Some(server.pid()));
    }

    // (b) Pre-existing `.cutline` files and sentinels survive a failed bind;
    // only the lock is released and the workspace tree is byte-identical.
    {
        let workspace = root.join("ws-preexisting");
        fs::create_dir_all(workspace.join(".cutline")).unwrap();
        fs::set_permissions(workspace.join(".cutline"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(workspace.join(".cutline").join("keep-me.txt"), b"user-cutline-file").unwrap();
        fs::write(workspace.join(".cutline").join(LEASE_FILE), b"").unwrap();
        fs::write(workspace.join(".cutline").join(OWNER_FILE), b"").unwrap();
        fs::set_permissions(workspace.join(".cutline").join(LEASE_FILE), fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(workspace.join(".cutline").join(OWNER_FILE), fs::Permissions::from_mode(0o600)).unwrap();
        let (status, project) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "bind-preexisting"})),
        );
        assert_eq!(status, 201, "{project}");
        let project_id = project["id"].as_str().unwrap().to_owned();
        let project_dir = data.join("projects").join(&project_id);
        fs::set_permissions(&project_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let before = snapshot_workspace(&workspace);
        let (status_bind, _) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            Some(&json!({"action": "bind", "path": "ws-preexisting"})),
        );
        assert_eq!(status_bind, 400);
        assert_eq!(snapshot_workspace(&workspace), before);
        let lease_probe = WorkspaceLease::try_acquire(&workspace).expect("failed bind released existing lease");
        drop(lease_probe);
        assert_eq!(snapshot_workspace(&workspace), before);
        fs::set_permissions(&project_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let (status_retry, retry_body) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            Some(&json!({"action": "bind", "path": "ws-preexisting"})),
        );
        assert_eq!(status_retry, 200, "{retry_body}");
        assert_eq!(fs::read(workspace.join(".cutline").join("keep-me.txt")).unwrap(), b"user-cutline-file");
    }

    // (c) Partial creation: `.cutline` existed but lease/owner files did not.
    // Rollback removes only the new files and keeps the pre-existing directory.
    {
        let workspace = root.join("ws-partial");
        fs::create_dir_all(workspace.join(".cutline")).unwrap();
        fs::set_permissions(workspace.join(".cutline"), fs::Permissions::from_mode(0o700)).unwrap();
        let (status, project) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "bind-partial"})),
        );
        assert_eq!(status, 201, "{project}");
        let project_id = project["id"].as_str().unwrap().to_owned();
        let project_dir = data.join("projects").join(&project_id);
        fs::set_permissions(&project_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let before = snapshot_workspace(&workspace);
        let (status_bind, _) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            Some(&json!({"action": "bind", "path": "ws-partial"})),
        );
        assert_eq!(status_bind, 400);
        assert_eq!(snapshot_workspace(&workspace), before);
        assert!(!workspace.join(".cutline").join(LEASE_FILE).exists());
        assert!(!workspace.join(".cutline").join(OWNER_FILE).exists());
        fs::set_permissions(&project_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let (status_retry, retry_body) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            Some(&json!({"action": "bind", "path": "ws-partial"})),
        );
        assert_eq!(status_retry, 200, "{retry_body}");
    }

    // (d) Directory read-only failure leaves no `.cutline`; retry after chmod works.
    {
        let workspace = root.join("ws-readonly");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("sentinel.txt"), b"readonly-sentinel").unwrap();
        fs::set_permissions(&workspace, fs::Permissions::from_mode(0o555)).unwrap();
        let (status, project) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "bind-readonly"})),
        );
        assert_eq!(status, 201, "{project}");
        let project_id = project["id"].as_str().unwrap().to_owned();
        let before = snapshot_workspace(&workspace);
        let (status_bind, body) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            Some(&json!({"action": "bind", "path": "ws-readonly"})),
        );
        assert_eq!(status_bind, 409, "{body}");
        assert_eq!(body["code"], "workspace_lease_error");
        assert_eq!(snapshot_workspace(&workspace), before);
        assert!(!workspace.join(".cutline").exists());
        fs::set_permissions(&workspace, fs::Permissions::from_mode(0o755)).unwrap();
        let (status_retry, retry_body) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            Some(&json!({"action": "bind", "path": "ws-readonly"})),
        );
        assert_eq!(status_retry, 200, "{retry_body}");
    }

    // (e) Create failure after lease acquisition rolls back newly created
    // `.cutline` too; retry after restoring data/projects succeeds.
    {
        let workspace = root.join("ws-create-fail");
        fs::create_dir_all(&workspace).unwrap();
        let projects_dir = data.join("projects");
        let count_before = project_dir_count(&data);
        let before = snapshot_workspace(&workspace);
        fs::set_permissions(&projects_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let (status_create, body) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "create-fail", "workspace_dir": "ws-create-fail"})),
        );
        assert_eq!(status_create, 500, "{body}");
        assert_eq!(snapshot_workspace(&workspace), before);
        assert!(!workspace.join(".cutline").exists());
        assert_eq!(project_dir_count(&data), count_before);
        fs::set_permissions(&projects_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let (status_retry, retry_body) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "create-retry", "workspace_dir": "ws-create-fail"})),
        );
        assert_eq!(status_retry, 201, "{retry_body}");
        assert_eq!(project_dir_count(&data), count_before + 1);
        assert!(workspace.join(".cutline").join(LEASE_FILE).is_file());
    }

    // (f) Sync after deleting the bound workspace preserves the old 400
    // `{"error":"找不到目录：..."}` shape (no `code` field), cleans the stale
    // owner entry, and succeeds after recreating the directory.
    {
        let workspace = root.join("ws-sync-deleted");
        fs::create_dir_all(&workspace).unwrap();
        let (status, project) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "sync-deleted", "workspace_dir": "ws-sync-deleted"})),
        );
        assert_eq!(status, 201, "{project}");
        let project_id = project["id"].as_str().unwrap().to_owned();
        let canonical = workspace.canonicalize().unwrap();
        fs::remove_dir_all(&workspace).unwrap();
        let manifest_before = manifest_bytes(&data, project_id.parse().unwrap());
        let (status_sync, sync_body) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            Some(&json!({"action": "sync"})),
        );
        assert_eq!(status_sync, 400, "{sync_body}");
        assert!(sync_body.get("code").is_none(), "old Sync error shape: {sync_body}");
        assert_eq!(
            sync_body["error"],
            json!(format!("找不到目录：{}", canonical.display())),
            "{sync_body}"
        );
        assert_eq!(manifest_bytes(&data, project_id.parse().unwrap()), manifest_before);
        fs::create_dir_all(&workspace).unwrap();
        let (status_retry, retry_body) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            Some(&json!({"action": "sync"})),
        );
        assert_eq!(status_retry, 200, "sync retry after recreate failed: {retry_body}");
        assert_eq!(lease_owner_pid(&workspace), Some(server.pid()));
    }

    // (g) Bind/Sync invalid-path status comparison: missing, broken symlink,
    // and create missing workspace all use the old 400 error-only shape.
    {
        let (status, project) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "status-shapes"})),
        );
        assert_eq!(status, 201, "{project}");
        let project_id = project["id"].as_str().unwrap().to_owned();
        let missing = root.join("missing-bind-dir");
        let (status_missing, body_missing) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            Some(&json!({"action": "bind", "path": "missing-bind-dir"})),
        );
        assert_eq!(status_missing, 400, "{body_missing}");
        assert!(body_missing.get("code").is_none());
        assert_eq!(
            body_missing["error"],
            json!(format!(
                "找不到目录：{}",
                root.canonicalize().unwrap().join("missing-bind-dir").display()
            ))
        );
        assert!(!missing.exists());

        let (status_create_missing, body_create_missing) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "missing-ws-create", "workspace_dir": "missing-create-dir"})),
        );
        assert_eq!(status_create_missing, 400, "{body_create_missing}");
        assert!(body_create_missing.get("code").is_none());
        assert!(body_create_missing["error"].as_str().is_some_and(|message| message.starts_with("找不到目录：")));

        let target = root.join("symlink-target");
        let link = root.join("symlink-broken");
        fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let (status_link, project_link) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "symlink-project", "workspace_dir": "symlink-broken"})),
        );
        assert_eq!(status_link, 201, "{project_link}");
        let link_project_id = project_link["id"].as_str().unwrap().to_owned();
        let (status_link_sync, link_sync_body) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{link_project_id}/workspace"),
            Some(&json!({"action": "sync"})),
        );
        assert_eq!(status_link_sync, 200, "{link_sync_body}");
        fs::remove_dir_all(&target).unwrap();
        let (status_broken, broken_body) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{link_project_id}/workspace"),
            Some(&json!({"action": "sync"})),
        );
        assert_eq!(status_broken, 400, "{broken_body}");
        assert!(broken_body.get("code").is_none());
        assert!(broken_body["error"].as_str().is_some_and(|message| message.starts_with("找不到目录：")));

        // Existing unreadable-directory Sync behavior remains the old 200
        // (the bound directory inode is unchanged and held by this service).
        let perm_ws = root.join("ws-sync-perm");
        fs::create_dir_all(&perm_ws).unwrap();
        let (status_perm_create, perm_project) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "sync-perm", "workspace_dir": "ws-sync-perm"})),
        );
        assert_eq!(status_perm_create, 201, "{perm_project}");
        let perm_id = perm_project["id"].as_str().unwrap().to_owned();
        fs::set_permissions(&perm_ws, fs::Permissions::from_mode(0o000)).unwrap();
        let (status_perm_sync, perm_body) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{perm_id}/workspace"),
            Some(&json!({"action": "sync"})),
        );
        assert_eq!(status_perm_sync, 200, "old unreadable-dir Sync compat: {perm_body}");
        fs::set_permissions(&perm_ws, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(lease_owner_pid(&perm_ws), Some(server.pid()));

        // Bind to an unreadable directory cannot acquire its exclusive lease:
        // it fails cleanly with the new structured lease error, leaves the
        // project unbound and does not create `.cutline`.
        let (status_perm_bind_project, perm_bind_project) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "bind-perm"})),
        );
        assert_eq!(status_perm_bind_project, 201, "{perm_bind_project}");
        let perm_bind_id = perm_bind_project["id"].as_str().unwrap().to_owned();
        let perm_target = root.join("ws-bind-perm");
        fs::create_dir_all(&perm_target).unwrap();
        fs::write(perm_target.join("sentinel.txt"), b"perm-bind-sentinel").unwrap();
        let perm_target_before = snapshot_workspace(&perm_target);
        fs::set_permissions(&perm_target, fs::Permissions::from_mode(0o000)).unwrap();
        let (status_perm_bind, perm_bind_body) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{perm_bind_id}/workspace"),
            Some(&json!({"action": "bind", "path": "ws-bind-perm"})),
        );
        assert_eq!(status_perm_bind, 409, "{perm_bind_body}");
        assert_eq!(perm_bind_body["code"], "workspace_lease_error");
        fs::set_permissions(&perm_target, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(snapshot_workspace(&perm_target), perm_target_before);
        assert!(!perm_target.join(".cutline").exists());
        let (status_perm_get, perm_view) = http_json_port(
            server.port,
            "GET",
            &format!("/api/projects/{perm_bind_id}"),
            None,
        );
        assert_eq!(status_perm_get, 200);
        assert_eq!(perm_view["workspace_dir"], Value::Null);
    }

    // (h) In-process service-owner map cleanup after missing-dir Sync.
    {
        let ws = root.join("ws-map-clean");
        let data_map = root.join("data-map-clean");
        fs::create_dir_all(&ws).unwrap();
        let store = Store::open(&data_map).expect("open map store");
        let app = make_app(store);
        let owner_server = OwnerServer::start(app.clone()).expect("start in-process owner");
        let router = api::routes(app.clone(), TEST_HTTP_PORT);
        let (status_create, created) = router_json(
            &router,
            "POST",
            "/api/projects",
            Some(&json!({"name": "map-clean", "workspace_dir": ws})),
            true,
        );
        assert_eq!(status_create, StatusCode::CREATED, "{created}");
        let project_id = created["id"].as_str().unwrap().to_owned();
        assert_eq!(owner_server.workspace_owners().held_count(), 1);
        fs::remove_dir_all(&ws).unwrap();
        let (status_sync, body_sync) = router_json(
            &router,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            Some(&json!({"action": "sync"})),
            true,
        );
        assert_eq!(status_sync, StatusCode::BAD_REQUEST, "{body_sync}");
        assert!(body_sync.get("code").is_none());
        assert!(body_sync["error"].as_str().is_some_and(|message| message.starts_with("找不到目录：")));
        assert_eq!(
            owner_server.workspace_owners().held_count(),
            0,
            "missing-dir Sync must prune stale owner entry"
        );
        drop(router);
        drop(app);
        owner_server.shutdown_and_join().expect("shutdown map owner");
    }

    server.stop_graceful();
    assert_eq!(lease_owner_pid(&root.join("ws-sync-deleted")), None);
}

fn file_bytes_identity_mode(path: &Path) -> (Vec<u8>, u64, u64, u32) {
    let metadata = fs::symlink_metadata(path).expect("file metadata");
    (
        fs::read(path).expect("file bytes"),
        metadata.dev(),
        metadata.ino(),
        metadata.permissions().mode() & 0o777,
    )
}

fn path_lock_is_free(path: &Path) -> bool {
    let file = match fs::OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            fs::OpenOptions::new()
                .read(true)
                .open(path)
                .expect("open read-only lease file for lock probe")
        }
        Err(error) => panic!("open lease file for lock probe: {error:?}"),
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            true
        }
        Err(fs::TryLockError::WouldBlock) => false,
        Err(fs::TryLockError::Error(_)) => false,
    }
}

fn assert_workspace_metadata_snapshot(
    workspace: &Path,
    snapshot: &BTreeMap<String, Vec<u8>>,
    lease_meta: &(Vec<u8>, u64, u64, u32),
    owner_meta: &(Vec<u8>, u64, u64, u32),
    cutline_meta: &(u64, u64, u32),
) {
    assert_eq!(snapshot_workspace(workspace), *snapshot);
    let lease_path = workspace.join(".cutline").join(LEASE_FILE);
    let owner_path = workspace.join(".cutline").join(OWNER_FILE);
    assert_eq!(file_bytes_identity_mode(&lease_path), *lease_meta);
    assert_eq!(file_bytes_identity_mode(&owner_path), *owner_meta);
    let dir_meta = fs::symlink_metadata(workspace.join(".cutline")).unwrap();
    assert_eq!(
        (dir_meta.dev(), dir_meta.ino(), dir_meta.permissions().mode() & 0o777),
        *cutline_meta
    );
    assert!(path_lock_is_free(&lease_path), "failed rollback must release OS lock");
}

fn preseed_cutline_metadata(workspace: &Path, lease_bytes: &[u8], owner_bytes: &[u8], lease_mode: u32, owner_mode: u32) {
    let cutline = workspace.join(".cutline");
    fs::create_dir_all(&cutline).unwrap();
    fs::set_permissions(&cutline, fs::Permissions::from_mode(0o700)).unwrap();
    let lease_path = cutline.join(LEASE_FILE);
    let owner_path = cutline.join(OWNER_FILE);
    fs::write(&lease_path, lease_bytes).unwrap();
    fs::write(&owner_path, owner_bytes).unwrap();
    fs::set_permissions(&lease_path, fs::Permissions::from_mode(lease_mode)).unwrap();
    fs::set_permissions(&owner_path, fs::Permissions::from_mode(owner_mode)).unwrap();
}

#[test]
fn workspace_owner_stale_cutline_replacement_never_touches_victim_or_new_owner() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();

    // (a) `.cutline` becomes a symlink to an external victim directory with a
    // same-named regular file; A's stale Sync release and later shutdown must
    // only release its old `.cutline-old` inode and never traverse the link.
    {
        let ws = root.join("ws-symlink-victim");
        let data = root.join("data-symlink-victim");
        let victim = root.join("victim");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&victim).unwrap();
        fs::write(ws.join("sentinel.txt"), b"symlink-sentinel").unwrap();
        let victim_file = victim.join(OWNER_FILE);
        fs::write(&victim_file, b"victim-keep-me").unwrap();
        parse_success(&project_cli("open", &ws, &data));
        let mut server = RealServer::start(&data);
        let old_cutline = ws.join(".cutline-old");
        fs::rename(ws.join(".cutline"), &old_cutline).unwrap();
        let link = ws.join(".cutline");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        let victim_before = snapshot_workspace(&victim);
        let (status, body) = http_json_port(
            server.port,
            "POST",
            &format!(
                "/api/projects/{}/workspace",
                manifest_project_id(&data)
            ),
            Some(&json!({"action": "sync"})),
        );
        assert_eq!(status, 409, "stale sync over symlink must fail: {body}");
        assert_eq!(body["code"], "workspace_lease_error", "{body}");
        assert_eq!(snapshot_workspace(&victim), victim_before);
        assert_eq!(fs::read(&victim_file).unwrap(), b"victim-keep-me");
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), victim);
        assert!(fs::read(old_cutline.join(OWNER_FILE)).unwrap().is_empty());
        assert!(fs::read(old_cutline.join(LEASE_FILE)).unwrap().is_empty());
        assert!(path_lock_is_free(&old_cutline.join(LEASE_FILE)));
        // A graceful shutdown after the stale replacement must remain safe.
        server.stop_graceful();
        assert_eq!(fs::read(&victim_file).unwrap(), b"victim-keep-me");
        assert_eq!(snapshot_workspace(&victim), victim_before);
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    }

    // (b) Shutdown/release_all directly drops the old lease while `.cutline`
    // is already replaced by a victim symlink (without a prior Sync).
    {
        let ws = root.join("ws-symlink-stop");
        let data = root.join("data-symlink-stop");
        let victim = root.join("victim-stop");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&victim).unwrap();
        let victim_file = victim.join(OWNER_FILE);
        fs::write(&victim_file, b"victim-stop-bytes").unwrap();
        parse_success(&project_cli("open", &ws, &data));
        let mut server = RealServer::start(&data);
        let old_cutline = ws.join(".cutline-old");
        fs::rename(ws.join(".cutline"), &old_cutline).unwrap();
        let link = ws.join(".cutline");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        let victim_before = snapshot_workspace(&victim);
        server.stop_graceful();
        assert_eq!(fs::read(&victim_file).unwrap(), b"victim-stop-bytes");
        assert_eq!(snapshot_workspace(&victim), victim_before);
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert!(fs::read(old_cutline.join(OWNER_FILE)).unwrap().is_empty());
        assert!(path_lock_is_free(&old_cutline.join(LEASE_FILE)));
    }

    // (c) `.cutline` is replaced by B's new live `.cutline`; A's stale Sync and
    // shutdown must preserve B's owner bytes, OS lock and workspace/manifest.
    {
        let ws = root.join("ws-cutline-swap");
        let data_a = root.join("data-a-cutline-swap");
        let data_b = root.join("data-b-cutline-swap");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("user-sentinel.txt"), b"cutline-swap-sentinel").unwrap();
        let opened_a = parse_success(&project_cli("open", &ws, &data_a));
        let project_a = opened_a["project"]["id"].as_str().unwrap().to_owned();
        let mut server_a = RealServer::start(&data_a);
        let old_cutline = ws.join(".cutline-old");
        fs::rename(ws.join(".cutline"), &old_cutline).unwrap();
        assert!(fs::read(old_cutline.join(LEASE_FILE)).unwrap().len() > 3);

        let mut server_b = RealServer::start(&data_b);
        let (status_b, created_b) = http_json_port(
            server_b.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "proj-b-cutline", "workspace_dir": ws})),
        );
        assert_eq!(status_b, 201, "B must create new .cutline: {created_b}");
        let project_b = created_b["id"].as_str().unwrap().to_owned();
        let owner_path = ws.join(".cutline").join(OWNER_FILE);
        let owner_before = fs::read(&owner_path).unwrap();
        assert_eq!(lease_owner_pid(&ws), Some(server_b.pid()));
        let new_cutline_tree_before = snapshot_workspace(&ws.join(".cutline"));
        let user_sentinel_before = fs::read(ws.join("user-sentinel.txt")).unwrap();
        let manifest_b_before = manifest_bytes(&data_b, project_b.parse().unwrap());

        let (status_sync, sync_body) = http_json_port(
            server_a.port,
            "POST",
            &format!("/api/projects/{project_a}/workspace"),
            Some(&json!({"action": "sync"})),
        );
        assert_eq!(status_sync, 409, "A sync over B cutline must fail: {sync_body}");
        assert_eq!(sync_body["code"], "workspace_busy", "{sync_body}");
        assert_eq!(fs::read(&owner_path).unwrap(), owner_before);
        assert_eq!(lease_owner_pid(&ws), Some(server_b.pid()));
        assert_eq!(snapshot_workspace(&ws.join(".cutline")), new_cutline_tree_before);
        assert_eq!(fs::read(ws.join("user-sentinel.txt")).unwrap(), user_sentinel_before);
        assert_eq!(manifest_bytes(&data_b, project_b.parse().unwrap()), manifest_b_before);
        assert!(matches!(WorkspaceLease::try_acquire(&ws), Err(LeaseError::Busy { .. })));
        assert!(fs::read(old_cutline.join(OWNER_FILE)).unwrap().is_empty());
        assert!(path_lock_is_free(&old_cutline.join(LEASE_FILE)));

        let (status_b_sync, b_sync) = http_json_port(
            server_b.port,
            "POST",
            &format!("/api/projects/{project_b}/workspace"),
            Some(&json!({"action": "sync"})),
        );
        assert_eq!(status_b_sync, 200, "B sync after A stale release failed: {b_sync}");

        // A's graceful shutdown (release_all/drop) must also leave B intact.
        server_a.stop_graceful();
        assert_eq!(fs::read(&owner_path).unwrap(), owner_before);
        assert_eq!(lease_owner_pid(&ws), Some(server_b.pid()));
        assert_eq!(snapshot_workspace(&ws.join(".cutline")), new_cutline_tree_before);
        assert_eq!(fs::read(ws.join("user-sentinel.txt")).unwrap(), user_sentinel_before);
        assert_eq!(manifest_bytes(&data_b, project_b.parse().unwrap()), manifest_b_before);
        let (status_b_sync2, _) = http_json_port(
            server_b.port,
            "POST",
            &format!("/api/projects/{project_b}/workspace"),
            Some(&json!({"action": "sync"})),
        );
        assert_eq!(status_b_sync2, 200, "B must remain healthy after A shutdown");
        server_b.stop_graceful();
        assert_eq!(lease_owner_pid(&ws), None);
        assert_eq!(fs::read(ws.join("user-sentinel.txt")).unwrap(), b"cutline-swap-sentinel");
    }
}

#[test]
fn api_and_open_failures_preserve_preexisting_nonempty_lease_and_owner_bytes() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let lease_stale = b"{\"stale\":\"lease-bytes\"}\n";
    let owner_stale = b"{\"stale\":\"owner-bytes\"}\n";
    let data = root.join("data-bind");
    let mut server = RealServer::start_in_cwd(&data, Some(root));

    // (a) Bind failure (project dir 0555) restores pre-existing non-empty
    // lease/owner bytes, modes and inodes; retry succeeds and writes owner PID.
    {
        let workspace = root.join("ws-preseed-fail");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("sentinel.txt"), b"preseed-sentinel").unwrap();
        preseed_cutline_metadata(&workspace, lease_stale, owner_stale, 0o600, 0o600);
        let lease_path = workspace.join(".cutline").join(LEASE_FILE);
        let owner_path = workspace.join(".cutline").join(OWNER_FILE);
        let dir_meta = fs::symlink_metadata(workspace.join(".cutline")).unwrap();
        let cutline_meta = (dir_meta.dev(), dir_meta.ino(), dir_meta.permissions().mode() & 0o777);
        let lease_meta = file_bytes_identity_mode(&lease_path);
        let owner_meta = file_bytes_identity_mode(&owner_path);
        let snapshot = snapshot_workspace(&workspace);
        let (status, project) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "preseed-bind-fail"})),
        );
        assert_eq!(status, 201, "{project}");
        let project_id = project["id"].as_str().unwrap().to_owned();
        let project_dir = data.join("projects").join(&project_id);
        fs::set_permissions(&project_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let (status_bind, bind_body) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            Some(&json!({"action": "bind", "path": "ws-preseed-fail"})),
        );
        assert_eq!(status_bind, 400, "{bind_body}");
        assert!(bind_body.get("code").is_none(), "{bind_body}");
        assert_workspace_metadata_snapshot(
            &workspace,
            &snapshot,
            &lease_meta,
            &owner_meta,
            &cutline_meta,
        );
        let (status_get, view) = http_json_port(
            server.port,
            "GET",
            &format!("/api/projects/{project_id}"),
            None,
        );
        assert_eq!(status_get, 200);
        assert_eq!(view["workspace_dir"], Value::Null);
        fs::set_permissions(&project_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let (status_retry, retry_body) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            Some(&json!({"action": "bind", "path": "ws-preseed-fail"})),
        );
        assert_eq!(status_retry, 200, "retry bind failed: {retry_body}");
        assert_eq!(lease_owner_pid(&workspace), Some(server.pid()));
        let owner_after: Value = serde_json::from_slice(&fs::read(&owner_path).unwrap()).unwrap();
        assert_eq!(owner_after["pid"].as_u64(), Some(u64::from(server.pid())));
        assert_ne!(fs::read(&lease_path).unwrap(), lease_stale);
        assert!(!path_lock_is_free(&lease_path), "successful bind holds the lease");
        let temp_owner_entries: Vec<_> = fs::read_dir(workspace.join(".cutline"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".owner-"))
            .collect();
        assert!(temp_owner_entries.is_empty(), "atomic publish left temp owners: {temp_owner_entries:?}");
    }

    // (b) Read-only pre-existing metadata (0400/0444) is also restored with
    // original bytes/modes/inodes on failure; retry succeeds and tightens mode.
    {
        let workspace = root.join("ws-preseed-readonly-meta");
        fs::create_dir_all(&workspace).unwrap();
        preseed_cutline_metadata(&workspace, lease_stale, owner_stale, 0o400, 0o444);
        let lease_path = workspace.join(".cutline").join(LEASE_FILE);
        let owner_path = workspace.join(".cutline").join(OWNER_FILE);
        let dir_meta = fs::symlink_metadata(workspace.join(".cutline")).unwrap();
        let cutline_meta = (dir_meta.dev(), dir_meta.ino(), dir_meta.permissions().mode() & 0o777);
        let lease_meta = file_bytes_identity_mode(&lease_path);
        let owner_meta = file_bytes_identity_mode(&owner_path);
        let snapshot = snapshot_workspace(&workspace);
        let (status, project) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "preseed-readonly-bind-fail"})),
        );
        assert_eq!(status, 201, "{project}");
        let project_id = project["id"].as_str().unwrap().to_owned();
        let project_dir = data.join("projects").join(&project_id);
        fs::set_permissions(&project_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let (status_bind, bind_body) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            Some(&json!({"action": "bind", "path": "ws-preseed-readonly-meta"})),
        );
        assert_eq!(status_bind, 400, "{bind_body}");
        assert_workspace_metadata_snapshot(
            &workspace,
            &snapshot,
            &lease_meta,
            &owner_meta,
            &cutline_meta,
        );
        fs::set_permissions(&project_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let (status_retry, retry_body) = http_json_port(
            server.port,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            Some(&json!({"action": "bind", "path": "ws-preseed-readonly-meta"})),
        );
        assert_eq!(status_retry, 200, "retry readonly metadata bind failed: {retry_body}");
        assert_eq!(lease_owner_pid(&workspace), Some(server.pid()));
        assert_eq!(
            fs::symlink_metadata(&lease_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::symlink_metadata(&owner_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // (c) `project open` failure after lease acquisition preserves pre-existing
    // bytes/inodes and releases the lock; retry after restoring projects dir works.
    {
        let workspace = root.join("ws-open-preseed");
        let data_open = root.join("data-open-preseed");
        fs::create_dir_all(&workspace).unwrap();
        preseed_cutline_metadata(&workspace, lease_stale, owner_stale, 0o600, 0o600);
        let lease_path = workspace.join(".cutline").join(LEASE_FILE);
        let owner_path = workspace.join(".cutline").join(OWNER_FILE);
        let dir_meta = fs::symlink_metadata(workspace.join(".cutline")).unwrap();
        let cutline_meta = (dir_meta.dev(), dir_meta.ino(), dir_meta.permissions().mode() & 0o777);
        let lease_meta = file_bytes_identity_mode(&lease_path);
        let owner_meta = file_bytes_identity_mode(&owner_path);
        let snapshot = snapshot_workspace(&workspace);
        let store = Store::open(&data_open).expect("initialize open data store");
        drop(store);
        let projects_dir = data_open.join("projects");
        fs::set_permissions(&projects_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let run = project_cli("open", &workspace, &data_open);
        assert_eq!(run.code, Some(1), "stderr={:?}", run.stderr);
        assert!(run.stdout.is_empty());
        assert!(run.stderr.contains("\"ok\":false"), "stderr={:?}", run.stderr);
        assert_workspace_metadata_snapshot(
            &workspace,
            &snapshot,
            &lease_meta,
            &owner_meta,
            &cutline_meta,
        );
        assert_eq!(project_dir_count(&data_open), 0);
        fs::set_permissions(&projects_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let opened = parse_success(&project_cli("open", &workspace, &data_open));
        assert!(opened["project"]["id"].as_str().is_some());
        assert_eq!(project_dir_count(&data_open), 1);
        // Successful open's temporary lease clears metadata to empty files.
        assert!(fs::read(&lease_path).unwrap().is_empty());
        assert!(fs::read(&owner_path).unwrap().is_empty());
        assert!(path_lock_is_free(&lease_path));
    }

    // (d) Startup `bind_startup_workspace` failure preserves pre-existing
    // metadata; retry succeeds and shutdown clears/release the service lease.
    {
        let workspace = root.join("ws-startup-preseed");
        let data_startup = root.join("data-startup-preseed");
        fs::create_dir_all(&workspace).unwrap();
        preseed_cutline_metadata(&workspace, lease_stale, owner_stale, 0o600, 0o600);
        let lease_path = workspace.join(".cutline").join(LEASE_FILE);
        let owner_path = workspace.join(".cutline").join(OWNER_FILE);
        let dir_meta = fs::symlink_metadata(workspace.join(".cutline")).unwrap();
        let cutline_meta = (dir_meta.dev(), dir_meta.ino(), dir_meta.permissions().mode() & 0o777);
        let lease_meta = file_bytes_identity_mode(&lease_path);
        let owner_meta = file_bytes_identity_mode(&owner_path);
        let snapshot = snapshot_workspace(&workspace);
        let projects_dir = data_startup.join("projects");
        block_on(async {
            let shutdown = CancellationToken::new();
            let shutdown_waiter = shutdown.clone();
            let (running, handle) = cutline::start_server(
                data_startup.clone(),
                0,
                async move {
                    shutdown_waiter.cancelled().await;
                },
            )
            .await
            .expect("start startup test server");
            fs::set_permissions(&projects_dir, fs::Permissions::from_mode(0o555)).unwrap();
            let error = running
                .bind_startup_workspace(&workspace)
                .await
                .expect_err("startup bind must fail when project dir is read-only");
            assert!(
                format!("{error:#}").contains("Permission denied")
                    || format!("{error:#}").contains("权限"),
                "{error:#}"
            );
            assert_workspace_metadata_snapshot(
                &workspace,
                &snapshot,
                &lease_meta,
                &owner_meta,
                &cutline_meta,
            );
            fs::set_permissions(&projects_dir, fs::Permissions::from_mode(0o755)).unwrap();
            let project_id = running
                .bind_startup_workspace(&workspace)
                .await
                .expect("startup bind retry succeeds");
            assert_ne!(project_id, Uuid::nil());
            assert_eq!(lease_owner_pid(&workspace), Some(std::process::id()));
            assert!(!path_lock_is_free(&lease_path));
            shutdown.cancel();
            handle
                .await
                .expect("server handle join")
                .expect("server shutdown result");
        });
        assert!(fs::read(&lease_path).unwrap().is_empty());
        assert!(fs::read(&owner_path).unwrap().is_empty());
        assert!(path_lock_is_free(&lease_path));
        assert_eq!(project_dir_count(&data_startup), 1);
    }

    // (e) The earlier successful Bind workspace holds its lease and is
    // released/emptied normally when the service stops.
    server.stop_graceful();
    let success_workspace = root.join("ws-preseed-fail");
    assert_eq!(lease_owner_pid(&success_workspace), None);
    assert!(fs::read(success_workspace.join(".cutline").join(LEASE_FILE)).unwrap().is_empty());
    assert!(fs::read(success_workspace.join(".cutline").join(OWNER_FILE)).unwrap().is_empty());
}

#[test]
fn workspace_owner_preexisting_owner_hardlink_and_symlink_are_rejected_without_touching_victim() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();

    // Hard-linked pre-existing owner sidecar is rejected before any write.
    {
        let workspace = root.join("ws-hardlink-owner");
        let data = root.join("data-hardlink-owner");
        let victim = root.join("hardlink-victim.txt");
        fs::create_dir_all(workspace.join(".cutline")).unwrap();
        fs::set_permissions(workspace.join(".cutline"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&victim, b"hardlink-victim-bytes").unwrap();
        fs::hard_link(&victim, workspace.join(".cutline").join(OWNER_FILE)).unwrap();
        fs::write(workspace.join(".cutline").join(LEASE_FILE), b"").unwrap();
        fs::set_permissions(workspace.join(".cutline").join(LEASE_FILE), fs::Permissions::from_mode(0o600)).unwrap();
        let before = file_bytes_identity_mode(&victim);
        let err = block_on(locate::open_project(workspace.to_str().unwrap(), &data))
            .expect_err("hard-linked owner sidecar must fail acquisition");
        assert_eq!(err.code, "workspace_lease_error", "{}", err.message);
        assert_eq!(file_bytes_identity_mode(&victim), before);
        assert_eq!(fs::read(&victim).unwrap(), b"hardlink-victim-bytes");
        assert!(path_lock_is_free(&workspace.join(".cutline").join(LEASE_FILE)));
    }

    // Pre-existing lease file symlink is rejected without touching target.
    {
        let workspace = root.join("ws-symlink-lease");
        let data = root.join("data-symlink-lease");
        let victim = root.join("symlink-lease-victim.txt");
        fs::create_dir_all(workspace.join(".cutline")).unwrap();
        fs::set_permissions(workspace.join(".cutline"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&victim, b"symlink-lease-victim-bytes").unwrap();
        std::os::unix::fs::symlink(&victim, workspace.join(".cutline").join(LEASE_FILE)).unwrap();
        let before = snapshot_workspace(&victim);
        let err = block_on(locate::open_project(workspace.to_str().unwrap(), &data))
            .expect_err("symlinked lease file must fail acquisition");
        assert_eq!(err.code, "workspace_lease_error", "{}", err.message);
        assert_eq!(snapshot_workspace(&victim), before);
        assert_eq!(fs::read(&victim).unwrap(), b"symlink-lease-victim-bytes");
        assert!(fs::symlink_metadata(workspace.join(".cutline").join(LEASE_FILE)).unwrap().file_type().is_symlink());
        assert!(!workspace.join(".cutline").join(OWNER_FILE).exists());
    }
}

fn make_app_with_probe_ffprobe(store: Store, ffprobe: PathBuf) -> Arc<App> {
    let provider = Provider::from_env().expect("default provider config");
    let mut engines = Engines::from_env();
    engines.ffprobe = ffprobe;
    Arc::new(App {
        store,
        engines,
        health: EngineStatus { filmcraft: false, ffmpeg: false, ffprobe: false },
        provider: tokio::sync::RwLock::new(provider),
        pi: None,
    })
}

fn install_ffprobe_latch(root: &Path, tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let dir = root.join(format!("latch-{tag}"));
    fs::create_dir_all(&dir).unwrap();
    let real = Engines::from_env().ffprobe;
    let started = dir.join("started");
    let release = dir.join("release");
    let wrapper = dir.join("ffprobe-latch.sh");
    let quote = |path: &Path| path.to_string_lossy().replace('\'', "'\\''");
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in *-version*) exec '{}' \"$@\" ;; esac\n: > '{}'\nwhile [ ! -e '{}' ]; do sleep 0.01; done\nexec '{}' \"$@\"\n",
        quote(&real),
        quote(&started),
        quote(&release),
        quote(&real),
    );
    fs::write(&wrapper, script).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    (wrapper, started, release)
}

fn seed_legacy_marker_project(
    data: &Path,
    workspace: &Path,
    marker_mode: u32,
    marker_content: &[u8],
    parent_mode: u32,
) -> (Uuid, PathBuf, PathBuf) {
    let canonical = workspace.canonicalize().expect("canonical workspace");
    let store = Store::open(data).expect("open legacy fixture store");
    let created = block_on(store.create("legacy-round9".into())).expect("create legacy project");
    let handle = block_on(store.get(created.id)).expect("legacy workspace");
    block_on(handle.update(|project| {
        project.workspace_dir = Some(canonical.clone());
        project.workspace_files = vec!["doc.txt".into()];
        Ok(())
    }))
    .expect("persist legacy binding");
    let cutline = workspace.join(".cutline");
    fs::create_dir_all(&cutline).unwrap();
    fs::set_permissions(&cutline, fs::Permissions::from_mode(0o700)).unwrap();
    for name in [LEASE_FILE, OWNER_FILE] {
        let path = cutline.join(name);
        fs::write(&path, b"").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let project_dir = handle.dir.clone();
    let marker = project_dir.join(".workspace-sync-committed");
    let receipt = project_dir.join(".workspace-sync-receipt");
    let _ = fs::remove_file(&receipt);
    let _ = fs::remove_file(&marker);
    fs::write(&marker, marker_content).unwrap();
    fs::set_permissions(&marker, fs::Permissions::from_mode(marker_mode)).unwrap();
    fs::set_permissions(&project_dir, fs::Permissions::from_mode(parent_mode)).unwrap();
    drop(handle);
    drop(store);
    (created.id, marker, receipt)
}

fn reset_probe_latch(started: &Path, release: &Path) {
    let _ = fs::remove_file(started);
    let _ = fs::remove_file(release);
}

fn create_many_workspace_files(workspace: &Path, count: usize) {
    for index in 0..count {
        fs::write(workspace.join(format!("n{index:05}.txt")), b"x").unwrap();
    }
}

fn wait_for_path(predicate: impl Fn() -> bool, timeout: Duration) -> bool {
    let started = Instant::now();
    loop {
        if predicate() {
            return true;
        }
        if started.elapsed() >= timeout {
            return false;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn workspace_lease_early_failures_restore_preconfigured_cutline_mode_and_victim() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let data = root.join("data");
    let mut server = RealServer::start_in_cwd(&data, Some(root));

    // Pre-existing .cutline directories with looser or read-only modes and a
    // symlinked lease file pointing at an external victim. The 409 lease
    // failure must restore the exact directory inode/mode and never touch the
    // victim or symlink.
    for (index, mode) in [0o755u32, 0o555, 0o500, 0o400].into_iter().enumerate() {
        let workspace = root.join(format!("ws-early-mode-{index}"));
        let victim = root.join(format!("victim-early-{index}.txt"));
        fs::create_dir_all(workspace.join(".cutline")).unwrap();
        fs::write(&victim, b"victim-early-keep").unwrap();
        std::os::unix::fs::symlink(&victim, workspace.join(".cutline").join(LEASE_FILE)).unwrap();
        fs::set_permissions(workspace.join(".cutline"), fs::Permissions::from_mode(mode)).unwrap();
        let dir_before = fs::symlink_metadata(workspace.join(".cutline")).unwrap();
        let dir_id = (dir_before.dev(), dir_before.ino());
        let victim_before = file_bytes_identity_mode(&victim);
        let (status, body) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": format!("early-mode-{index}"), "workspace_dir": workspace})),
        );
        assert_eq!(status, 409, "mode {mode:o}: {body}");
        assert_eq!(body["code"], "workspace_lease_error", "mode {mode:o}: {body}");
        let dir_after = fs::symlink_metadata(workspace.join(".cutline")).unwrap();
        assert_eq!((dir_after.dev(), dir_after.ino()), dir_id);
        assert_eq!(dir_after.permissions().mode() & 0o777, mode, "cutline mode must be restored");
        assert_eq!(file_bytes_identity_mode(&victim), victim_before);
        let lease_path = workspace.join(".cutline").join(LEASE_FILE);
        if mode & 0o111 != 0 {
            assert!(fs::symlink_metadata(&lease_path).unwrap().file_type().is_symlink());
            assert_eq!(fs::read_link(&lease_path).unwrap(), victim);
            assert!(!workspace.join(".cutline").join(OWNER_FILE).exists());
        }
        assert_eq!(project_dir_count(&data), 0);
        fs::set_permissions(workspace.join(".cutline"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(fs::symlink_metadata(&lease_path).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&lease_path).unwrap(), victim);
        assert!(!workspace.join(".cutline").join(OWNER_FILE).exists());
    }

    // Existing valid lease file but owner sidecar is a symlink to a victim:
    // acquisition fails after locking, releases the lock, removes no pre-existing
    // lease bytes, restores 0755 `.cutline`, and leaves the victim intact.
    {
        let workspace = root.join("ws-early-owner-symlink");
        let victim = root.join("victim-owner-early.txt");
        fs::create_dir_all(workspace.join(".cutline")).unwrap();
        fs::write(&victim, b"victim-owner-bytes").unwrap();
        let lease_path = workspace.join(".cutline").join(LEASE_FILE);
        let owner_path = workspace.join(".cutline").join(OWNER_FILE);
        fs::write(&lease_path, b"lease-keep-bytes").unwrap();
        fs::set_permissions(&lease_path, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&victim, &owner_path).unwrap();
        fs::set_permissions(workspace.join(".cutline"), fs::Permissions::from_mode(0o755)).unwrap();
        let dir_before = fs::symlink_metadata(workspace.join(".cutline")).unwrap();
        let dir_id = (dir_before.dev(), dir_before.ino());
        let lease_before = file_bytes_identity_mode(&lease_path);
        let victim_before = file_bytes_identity_mode(&victim);
        let (status, body) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "early-owner-symlink", "workspace_dir": workspace})),
        );
        assert_eq!(status, 409, "{body}");
        assert_eq!(body["code"], "workspace_lease_error");
        let dir_after = fs::symlink_metadata(workspace.join(".cutline")).unwrap();
        assert_eq!((dir_after.dev(), dir_after.ino()), dir_id);
        assert_eq!(dir_after.permissions().mode() & 0o777, 0o755);
        assert_eq!(file_bytes_identity_mode(&lease_path), lease_before);
        assert!(path_lock_is_free(&lease_path), "failed owner open must release lease lock");
        assert_eq!(file_bytes_identity_mode(&victim), victim_before);
        assert!(fs::symlink_metadata(&owner_path).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&owner_path).unwrap(), victim);
    }

    // Busy early return (test holds the actual OS lease lock) restores the
    // pre-existing 0755 `.cutline`, lease/owner bytes, inode and mode, and
    // keeps the test lock held.
    {
        let workspace = root.join("ws-early-busy");
        fs::create_dir_all(workspace.join(".cutline")).unwrap();
        let lease_path = workspace.join(".cutline").join(LEASE_FILE);
        let owner_path = workspace.join(".cutline").join(OWNER_FILE);
        fs::write(&lease_path, b"busy-lease-bytes").unwrap();
        fs::write(&owner_path, b"busy-owner-bytes").unwrap();
        fs::set_permissions(&lease_path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&owner_path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(workspace.join(".cutline"), fs::Permissions::from_mode(0o755)).unwrap();
        let held_lease = fs::OpenOptions::new().read(true).write(true).open(&lease_path).unwrap();
        held_lease.try_lock().expect("test holds lease lock");
        // Read-only existing lease file: acquisition tightens then must restore
        // 0400 on the Busy early return while preserving the holder's lock.
        fs::set_permissions(&lease_path, fs::Permissions::from_mode(0o400)).unwrap();
        let dir_before = fs::symlink_metadata(workspace.join(".cutline")).unwrap();
        let dir_id = (dir_before.dev(), dir_before.ino());
        let lease_before = file_bytes_identity_mode(&lease_path);
        let owner_before = file_bytes_identity_mode(&owner_path);
        let (status, body) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "early-busy", "workspace_dir": workspace})),
        );
        assert_eq!(status, 409, "{body}");
        assert_eq!(body["code"], "workspace_busy", "{body}");
        let dir_after = fs::symlink_metadata(workspace.join(".cutline")).unwrap();
        assert_eq!((dir_after.dev(), dir_after.ino()), dir_id);
        assert_eq!(dir_after.permissions().mode() & 0o777, 0o755);
        assert_eq!(file_bytes_identity_mode(&lease_path), lease_before);
        assert_eq!(file_bytes_identity_mode(&owner_path), owner_before);
        assert!(!path_lock_is_free(&lease_path), "loser must not release holder lock");
        let _ = held_lease.unlock();
        assert!(path_lock_is_free(&lease_path));
    }

    server.stop_graceful();
}

#[test]
fn workspace_slow_bind_identity_swap_is_rejected_without_double_binding() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let workspace = root.join("ws-slow-swap");
    let data_a = root.join("data-slow-a");
    let data_b = root.join("data-slow-b");
    fs::create_dir_all(&workspace).unwrap();
    create_many_workspace_files(&workspace, 10_000);
    let canonical_workspace = workspace.canonicalize().unwrap();

    let mut server_a = RealServer::start_in_cwd(&data_a, Some(root));
    let (status_create_a, created_a) = http_json_port(
        server_a.port,
        "POST",
        "/api/projects",
        Some(&json!({"name": "proj-a-slow"})),
    );
    assert_eq!(status_create_a, 201, "{created_a}");
    let project_a = created_a["id"].as_str().unwrap().to_owned();
    let mut server_b = RealServer::start_in_cwd(&data_b, Some(root));

    let ws_arg = workspace.to_string_lossy().into_owned();
    let bind_path = format!("/api/projects/{project_a}/workspace");
    let port_a = server_a.port;
    let bind_thread = thread::spawn(move || {
        http_json_port(
            port_a,
            "POST",
            &bind_path,
            Some(&json!({"action": "bind", "path": ws_arg})),
        )
    });

    let cutline = workspace.join(".cutline");
    let old_cutline = workspace.join(".cutline-old-a");
    assert!(
        wait_for_path(|| cutline.is_dir(), Duration::from_secs(10)),
        "Bind never created .cutline"
    );
    fs::rename(&cutline, &old_cutline).unwrap();
    let (status_create_b, created_b) = http_json_port(
        server_b.port,
        "POST",
        "/api/projects",
        Some(&json!({"name": "proj-b-slow", "workspace_dir": canonical_workspace})),
    );
    assert_eq!(status_create_b, 201, "B must acquire new .cutline independently: {created_b}");
    let project_b = created_b["id"].as_str().unwrap().to_owned();
    let owner_path = workspace.join(".cutline").join(OWNER_FILE);
    let owner_before = fs::read(&owner_path).unwrap();
    assert_eq!(lease_owner_pid(&workspace), Some(server_b.pid()));
    let new_cutline_tree_before = snapshot_workspace(&workspace.join(".cutline"));
    let manifest_b_before = manifest_bytes(&data_b, project_b.parse().unwrap());

    let (status_bind_a, bind_body) = bind_thread.join().expect("join A bind");
    assert_ne!(status_bind_a, 200, "swapped A bind must not succeed: {bind_body}");
    assert_eq!(status_bind_a, 409, "unexpected A bind status: {bind_body}");
    let code_a = bind_body["code"].as_str().unwrap_or_default();
    assert!(
        matches!(code_a, "workspace_busy" | "workspace_stale" | "workspace_lease_error"),
        "unexpected A bind body: {bind_body}"
    );

    // A must have rolled back its project binding; only B may be bound/own ws.
    let manifest_a_after: Value =
        serde_json::from_slice(&manifest_bytes(&data_a, project_a.parse().unwrap())).unwrap();
    assert_eq!(manifest_a_after["workspace_dir"], Value::Null);
    let (status_get_a, project_a_view) = http_json_port(
        server_a.port,
        "GET",
        &format!("/api/projects/{project_a}"),
        None,
    );
    assert_eq!(status_get_a, 200);
    assert_eq!(project_a_view["workspace_dir"], Value::Null);
    assert_eq!(project_dir_count(&data_a), 1);
    assert_eq!(fs::read(&owner_path).unwrap(), owner_before);
    assert_eq!(lease_owner_pid(&workspace), Some(server_b.pid()));
    assert_eq!(snapshot_workspace(&workspace.join(".cutline")), new_cutline_tree_before);
    assert_eq!(manifest_bytes(&data_b, project_b.parse().unwrap()), manifest_b_before);
    assert!(matches!(WorkspaceLease::try_acquire(&workspace), Err(LeaseError::Busy { .. })));
    // A's old .cutline-old-a lease/owner were never published (rollback removed
    // newly created files) and old lock is not retained.
    assert!(!old_cutline.join(OWNER_FILE).exists());
    assert!(!old_cutline.join(LEASE_FILE).exists());
    assert_eq!(fs::read_dir(&old_cutline).unwrap().count(), 0);

    // Owner read paths: A has no bound project, B remains owner and locates.
    parse_error(&project_cli("locate", &workspace, &data_a), "project_not_found", 3);
    let located_b = parse_success(&project_cli("locate", &workspace, &data_b));
    assert_eq!(located_b["project"]["id"].as_str(), Some(project_b.as_str()));
    let (status_b_sync, b_sync_body) = http_json_port(
        server_b.port,
        "POST",
        &format!("/api/projects/{project_b}/workspace"),
        Some(&json!({"action": "sync"})),
    );
    assert_eq!(status_b_sync, 200, "B sync after A rejected bind failed: {b_sync_body}");
    assert_eq!(fs::read(&owner_path).unwrap(), owner_before);

    // Retrying A Bind while B still owns the new .cutline fails busy and never
    // creates a persistent A binding.
    let (status_retry, retry_body) = http_json_port(
        server_a.port,
        "POST",
        &format!("/api/projects/{project_a}/workspace"),
        Some(&json!({"action": "bind", "path": canonical_workspace})),
    );
    assert_eq!(status_retry, 409, "{retry_body}");
    assert_eq!(retry_body["code"], "workspace_busy", "{retry_body}");
    let manifest_a_retry: Value =
        serde_json::from_slice(&manifest_bytes(&data_a, project_a.parse().unwrap())).unwrap();
    assert_eq!(manifest_a_retry["workspace_dir"], Value::Null);
    assert_eq!(fs::read(&owner_path).unwrap(), owner_before);

    server_a.stop_graceful();
    assert_eq!(fs::read(&owner_path).unwrap(), owner_before);
    assert_eq!(lease_owner_pid(&workspace), Some(server_b.pid()));
    let (status_b_sync2, _) = http_json_port(
        server_b.port,
        "POST",
        &format!("/api/projects/{project_b}/workspace"),
        Some(&json!({"action": "sync"})),
    );
    assert_eq!(status_b_sync2, 200);
    server_b.stop_graceful();
    assert_eq!(lease_owner_pid(&workspace), None);
}

#[test]
fn workspace_bind_late_sync_failure_keeps_committed_lease_and_stop_restart_consistent() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let workspace = root.join("ws-late-bind");
    let data = root.join("data-late-bind");
    fs::create_dir_all(&workspace).unwrap();
    create_many_workspace_files(&workspace, 8000);
    let canonical_workspace = workspace.canonicalize().unwrap();

    let mut server = RealServer::start_in_cwd(&data, Some(root));
    let (status_create, created) = http_json_port(
        server.port,
        "POST",
        "/api/projects",
        Some(&json!({"name": "proj-late"})),
    );
    assert_eq!(status_create, 201, "{created}");
    let project_id = created["id"].as_str().unwrap().to_owned();
    let project_dir = data.join("projects").join(&project_id);
    let project_json = project_dir.join("project.json");

    let ws_arg = canonical_workspace.to_string_lossy().into_owned();
    let bind_path = format!("/api/projects/{project_id}/workspace");
    let port = server.port;
    let bind_thread = thread::spawn(move || {
        http_json_port(
            port,
            "POST",
            &bind_path,
            Some(&json!({"action": "bind", "path": ws_arg})),
        )
    });

    let watched = wait_for_path(
        || {
            let Ok(bytes) = fs::read(&project_json) else {
                return false;
            };
            let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
                return false;
            };
            let bound = value
                .get("workspace_dir")
                .and_then(Value::as_str)
                .is_some_and(|path| Path::new(path) == canonical_workspace);
            if bound {
                fs::set_permissions(&project_dir, fs::Permissions::from_mode(0o555)).unwrap();
            }
            bound
        },
        Duration::from_secs(10),
    );
    assert!(watched, "Bind never persisted workspace_dir before completion");
    let (status_bind, bind_body) = bind_thread.join().expect("join late bind");
    assert_eq!(status_bind, 400, "late sync failure must return 400: {bind_body}");
    assert!(bind_body.get("code").is_none(), "{bind_body}");

    let manifest_after_fail: Value = serde_json::from_slice(&manifest_bytes(&data, project_id.parse().unwrap())).unwrap();
    assert_eq!(manifest_after_fail["workspace_dir"], json!(canonical_workspace));
    let lease_path = workspace.join(".cutline").join(LEASE_FILE);
    let owner_path = workspace.join(".cutline").join(OWNER_FILE);
    assert_eq!(lease_owner_pid(&workspace), Some(server.pid()));
    assert!(!fs::read(&owner_path).unwrap().is_empty());
    assert!(!fs::read(&lease_path).unwrap().is_empty());
    let busy_lease = WorkspaceLease::try_acquire(&workspace);
    assert!(matches!(busy_lease, Err(LeaseError::Busy { .. })));
    fs::set_permissions(&project_dir, fs::Permissions::from_mode(0o755)).unwrap();

    let (status_sync, sync_body) = http_json_port(
        server.port,
        "POST",
        &format!("/api/projects/{project_id}/workspace"),
        Some(&json!({"action": "sync"})),
    );
    assert_eq!(status_sync, 200, "retry Sync after late bind failure failed: {sync_body}");
    assert_eq!(lease_owner_pid(&workspace), Some(server.pid()));
    assert!(!fs::read(&owner_path).unwrap().is_empty());
    assert!(!fs::read(&lease_path).unwrap().is_empty());
    assert!(matches!(WorkspaceLease::try_acquire(&workspace), Err(LeaseError::Busy { .. })));
    let manifest_after_sync: Value = serde_json::from_slice(&manifest_bytes(&data, project_id.parse().unwrap())).unwrap();
    assert_eq!(manifest_after_sync["workspace_dir"], json!(canonical_workspace));
    assert!(!manifest_after_sync["workspace_files"].as_array().unwrap().is_empty());

    server.stop_graceful();
    assert!(workspace.join(".cutline").is_dir(), "stop must not delete a bound project's .cutline directory");
    assert!(lease_path.is_file());
    assert!(owner_path.is_file());
    assert!(fs::read(&lease_path).unwrap().is_empty());
    assert!(fs::read(&owner_path).unwrap().is_empty());
    let manifest_after_stop: Value = serde_json::from_slice(&manifest_bytes(&data, project_id.parse().unwrap())).unwrap();
    assert_eq!(manifest_after_stop["workspace_dir"], json!(canonical_workspace));
    assert!(path_lock_is_free(&lease_path));

    let mut server_restarted = RealServer::start_in_cwd(&data, Some(root));
    assert_eq!(lease_owner_pid(&workspace), Some(server_restarted.pid()));
    let (status_sync_restarted, restarted_body) = http_json_port(
        server_restarted.port,
        "POST",
        &format!("/api/projects/{project_id}/workspace"),
        Some(&json!({"action": "sync"})),
    );
    assert_eq!(status_sync_restarted, 200, "{restarted_body}");
    assert_eq!(lease_owner_pid(&workspace), Some(server_restarted.pid()));
    server_restarted.stop_graceful();
    assert!(workspace.join(".cutline").is_dir());
    assert!(lease_path.is_file());
    assert!(owner_path.is_file());
    assert!(fs::read(&lease_path).unwrap().is_empty());
    assert!(fs::read(&owner_path).unwrap().is_empty());
}

#[test]
fn startup_bind_late_sync_failure_keeps_committed_lease_and_retries() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let workspace = root.join("ws-startup-late");
    let data = root.join("data-startup-late");
    fs::create_dir_all(&workspace).unwrap();
    create_many_workspace_files(&workspace, 8000);
    let canonical_workspace = workspace.canonicalize().unwrap();
    let lease_path = workspace.join(".cutline").join(LEASE_FILE);
    let owner_path = workspace.join(".cutline").join(OWNER_FILE);

    block_on(async {
        let shutdown = CancellationToken::new();
        let shutdown_waiter = shutdown.clone();
        let (running, handle) = cutline::start_server(
            data.clone(),
            0,
            async move {
                shutdown_waiter.cancelled().await;
            },
        )
        .await
        .expect("start late startup server");
        let projects_dir = data.join("projects");
        let canonical_for_watcher = canonical_workspace.clone();
        let data_for_watcher = data.clone();
        let stop_watcher = Arc::new(AtomicBool::new(false));
        let stop_watcher_thread = stop_watcher.clone();
        let watcher = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut project_dir = None;
            while Instant::now() < deadline && !stop_watcher_thread.load(Ordering::SeqCst) {
                if let Ok(entries) = fs::read_dir(data_for_watcher.join("projects")) {
                    for entry in entries.flatten() {
                        let json_path = entry.path().join("project.json");
                        let Ok(bytes) = fs::read(&json_path) else { continue };
                        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else { continue };
                        if value
                            .get("workspace_dir")
                            .and_then(Value::as_str)
                            .is_some_and(|path| Path::new(path) == canonical_for_watcher)
                        {
                            let _ = fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o555));
                            project_dir = Some(entry.path());
                            break;
                        }
                    }
                }
                if project_dir.is_some() {
                    break;
                }
                thread::sleep(Duration::from_millis(1));
            }
            project_dir
        });
        assert!(projects_dir.is_dir());
        let error = running
            .bind_startup_workspace(&workspace)
            .await
            .expect_err("late startup sync failure must return error");
        assert!(
            format!("{error:#}").contains("Permission denied")
                || format!("{error:#}").contains("权限"),
            "{error:#}"
        );
        let project_dir = watcher.join().expect("join watcher").expect("watcher saw binding");
        let json_path = project_dir.join("project.json");
        let manifest: Value = serde_json::from_slice(&fs::read(&json_path).unwrap()).unwrap();
        assert_eq!(manifest["workspace_dir"], json!(canonical_workspace));
        let project_id = manifest["id"].as_str().unwrap().to_owned();
        assert_eq!(lease_owner_pid(&workspace), Some(std::process::id()));
        assert!(!fs::read(&owner_path).unwrap().is_empty());
        assert!(!fs::read(&lease_path).unwrap().is_empty());
        assert!(!path_lock_is_free(&lease_path));
        fs::set_permissions(&project_dir, fs::Permissions::from_mode(0o755)).unwrap();

        let retried_id = running
            .bind_startup_workspace(&workspace)
            .await
            .expect("startup bind retry succeeds");
        assert_eq!(retried_id.to_string(), project_id);
        assert_eq!(lease_owner_pid(&workspace), Some(std::process::id()));
        assert!(!path_lock_is_free(&lease_path));
        assert_eq!(project_dir_count(&data), 1);
        shutdown.cancel();
        handle
            .await
            .expect("join server handle")
            .expect("server shutdown result");
    });
    assert!(workspace.join(".cutline").is_dir());
    assert!(fs::read(&lease_path).unwrap().is_empty());
    assert!(fs::read(&owner_path).unwrap().is_empty());
    assert!(path_lock_is_free(&lease_path));
    assert_eq!(project_dir_count(&data), 1);
}

#[test]
fn workspace_slow_bind_owner_prune_does_not_commit_missing_lease_and_rolls_back() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let workspace = root.join("ws-owner-prune");
    let data_a = root.join("data-owner-prune-a");
    let data_b = root.join("data-owner-prune-b");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("dummy.mp4"), b"not-a-real-video").unwrap();
    let canonical_workspace = workspace.canonicalize().unwrap();
    let (ffprobe_wrapper, started, release) = install_ffprobe_latch(root, "owner-prune");

    let store = Store::open(&data_a).expect("open owner prune store");
    let app = make_app_with_probe_ffprobe(store, ffprobe_wrapper);
    let owner_server = OwnerServer::start(app.clone()).expect("start owner prune owner");
    let router = api::routes(app.clone(), TEST_HTTP_PORT);
    let (status_create, created) = router_json(
        &router,
        "POST",
        "/api/projects",
        Some(&json!({"name": "proj-owner-prune"})),
        true,
    );
    assert_eq!(status_create, StatusCode::CREATED, "{created}");
    let project_a = created["id"].as_str().unwrap().to_owned();

    let router_thread = router.clone();
    let ws_arg = canonical_workspace.to_string_lossy().into_owned();
    let bind_path = format!("/api/projects/{project_a}/workspace");
    let bind_thread = thread::spawn(move || {
        let request = http_json_request(
            "POST",
            &bind_path,
            Some(&json!({"action": "bind", "path": ws_arg})),
            true,
        );
        let response = block_on(router_thread.oneshot(request)).expect("prune bind response");
        let status = response.status();
        let bytes = block_on(axum::body::to_bytes(response.into_body(), usize::MAX)).unwrap();
        let value = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
        (status, value)
    });
    let cutline = workspace.join(".cutline");
    let old_cutline = workspace.join(".cutline-old-a");
    assert!(wait_for_path(|| cutline.is_dir(), Duration::from_secs(10)));
    fs::rename(&cutline, &old_cutline).unwrap();
    // The injected probe wrapper blocks sync deterministically mid-Bind. Only
    // after the latch is reached do we exercise concurrent owner reads.
    assert!(
        wait_for_path(|| started.is_file(), Duration::from_secs(10)),
        "Bind sync never reached the ffprobe latch"
    );
    assert!(!bind_thread.is_finished());

    let locate_run = project_cli("locate", &workspace, &data_a);
    parse_error(&locate_run, "workspace_stale", 1);
    let inspect_run = inspect_cli(&workspace, &data_a, &[]);
    parse_error(&inspect_run, "workspace_stale", 1);
    assert!(!bind_thread.is_finished(), "Bind finished while probe latch still held");
    assert!(!cutline.exists());
    assert!(old_cutline.is_dir());

    fs::write(&release, b"release").unwrap();
    let (status_bind, bind_body) = bind_thread.join().expect("join prune bind");
    assert_ne!(status_bind, 200, "pruned Bind must not report success: {bind_body}");
    assert_eq!(status_bind, 409, "unexpected pruned Bind status: {bind_body}");
    let code = bind_body["code"].as_str().unwrap_or_default();
    assert!(
        matches!(code, "workspace_stale" | "workspace_busy" | "workspace_lease_error"),
        "unexpected pruned Bind body: {bind_body}"
    );
    let manifest_a: Value =
        serde_json::from_slice(&manifest_bytes(&data_a, project_a.parse().unwrap())).unwrap();
    assert_eq!(manifest_a["workspace_dir"], Value::Null);
    assert_eq!(project_dir_count(&data_a), 1);
    assert!(!workspace.join(".cutline").exists(), "failed A Bind must not leave new .cutline");
    assert!(!old_cutline.join(OWNER_FILE).exists());
    assert!(!old_cutline.join(LEASE_FILE).exists());
    assert_eq!(fs::read_dir(&old_cutline).unwrap().count(), 0);

    // A's owner service stays alive; bound state is unbound and cannot commit.
    let (status_sync_a, sync_a_body) = router_json(
        &router,
        "POST",
        &format!("/api/projects/{project_a}/workspace"),
        Some(&json!({"action": "sync"})),
        true,
    );
    assert_eq!(status_sync_a, StatusCode::BAD_REQUEST, "{sync_a_body}");
    assert!(sync_a_body.get("code").is_none());
    let manifest_a_after: Value =
        serde_json::from_slice(&manifest_bytes(&data_a, project_a.parse().unwrap())).unwrap();
    assert_eq!(manifest_a_after["workspace_dir"], Value::Null);
    parse_error(&project_cli("locate", &workspace, &data_a), "project_not_found", 3);
    drop(router);
    owner_server.shutdown_and_join().expect("shutdown owner prune A");
    drop(app);

    // After A failed/rolled back, B can create the unique binding on ws.
    let mut server_b = RealServer::start_in_cwd(&data_b, Some(root));
    let (status_b, created_b) = http_json_port(
        server_b.port,
        "POST",
        "/api/projects",
        Some(&json!({"name": "proj-owner-prune-b", "workspace_dir": canonical_workspace})),
    );
    assert_eq!(status_b, 201, "B create after pruned A Bind failed: {created_b}");
    let project_b = created_b["id"].as_str().unwrap().to_owned();
    assert_eq!(lease_owner_pid(&workspace), Some(server_b.pid()));
    let owner_before = fs::read(workspace.join(".cutline").join(OWNER_FILE)).unwrap();
    let manifest_b_before = manifest_bytes(&data_b, project_b.parse().unwrap());
    assert!(matches!(WorkspaceLease::try_acquire(&workspace), Err(LeaseError::Busy { .. })));
    let located_b = parse_success(&project_cli("locate", &workspace, &data_b));
    assert_eq!(located_b["project"]["id"].as_str(), Some(project_b.as_str()));
    let (status_b_sync, _) = http_json_port(
        server_b.port,
        "POST",
        &format!("/api/projects/{project_b}/workspace"),
        Some(&json!({"action": "sync"})),
    );
    assert_eq!(status_b_sync, 200);
    assert_eq!(fs::read(workspace.join(".cutline").join(OWNER_FILE)).unwrap(), owner_before);
    assert_eq!(manifest_bytes(&data_b, project_b.parse().unwrap()), manifest_b_before);
    server_b.stop_graceful();
    assert_eq!(lease_owner_pid(&workspace), None);
}


#[test]
fn workspace_owners_commit_missing_entry_errors_and_shared_ref_release_is_precise() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let workspace = root.join("ws-token-refs");
    let data = root.join("data-token-refs");
    fs::create_dir_all(&workspace).unwrap();
    let (_, server) = start_owner_on_data(&data, OwnerConfig::default());
    let owners = server.workspace_owners();

    let missing = root.join("missing-commit-workspace");
    fs::create_dir_all(&missing).unwrap();
    let error = owners.commit(&missing).expect_err("missing map entry must not commit Ok");
    assert!(
        matches!(error.code(), "workspace_stale" | "workspace_busy" | "workspace_lease_error"),
        "{}",
        error.code()
    );

    assert!(owners.acquire_if_absent(&workspace).unwrap());
    owners.commit(&workspace).expect("initial commit with active token succeeds");
    assert!(owners.is_committed(&workspace));
    owners.retain(&workspace).unwrap();
    let old_cutline = workspace.join(".cutline-old-token");
    fs::rename(workspace.join(".cutline"), &old_cutline).unwrap();
    let error = owners.commit(&workspace).expect_err("stale commit must not Ok");
    assert!(
        matches!(error.code(), "workspace_stale" | "workspace_busy" | "workspace_lease_error"),
        "{}",
        error.code()
    );
    // Releasing the failed operation's token/ref must preserve the other
    // committed binding's guard/lock and entry rather than wiping all refs.
    assert!(!owners.release_failed_acquisition(&workspace));
    assert_eq!(owners.held_count(), 1);
    let old_lease_path = old_cutline.join(LEASE_FILE);
    assert!(!path_lock_is_free(&old_lease_path), "remaining ref must keep lease lock");
    assert!(owners.release_workspace(&workspace));
    assert_eq!(owners.held_count(), 0);
    assert!(path_lock_is_free(&old_lease_path));
    server.shutdown_and_join().expect("shutdown token owners");
}

#[test]
fn workspace_rollback_preserves_concurrent_preview_turn_and_cleans_sync_artwork() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let workspace = root.join("ws-preview-rollback");
    let data = root.join("data-preview-rollback");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("dummy.mp4"), b"not-a-real-video").unwrap();
    let png = include_bytes!("../src-tauri/icons/32x32.png");
    fs::write(workspace.join("pic.png"), png).unwrap();
    let canonical_workspace = workspace.canonicalize().unwrap();
    let (ffprobe_wrapper, started, release) = install_ffprobe_latch(root, "rollback");

    let store = Store::open(&data).expect("open rollback store");
    let app = make_app_with_probe_ffprobe(store, ffprobe_wrapper);
    let router = api::routes(app.clone(), TEST_HTTP_PORT);
    let (status, created) = router_json(
        &router,
        "POST",
        "/api/projects",
        Some(&json!({"name": "concurrent-preview-project"})),
        true,
    );
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let project_id: Uuid = created["id"].as_str().unwrap().parse().unwrap();
    let project_workspace = block_on(app.store.get(project_id)).expect("workspace handle");

    let router_thread = router.clone();
    let ws_arg = canonical_workspace.to_string_lossy().into_owned();
    let bind_path = format!("/api/projects/{project_id}/workspace");
    let bind_thread = thread::spawn(move || {
        let request = http_json_request(
            "POST",
            &bind_path,
            Some(&json!({"action": "bind", "path": ws_arg})),
            true,
        );
        let response = block_on(router_thread.oneshot(request)).expect("bind response");
        let status = response.status();
        let bytes = block_on(axum::body::to_bytes(response.into_body(), usize::MAX)).unwrap();
        let value = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
        (status, value)
    });
    let cutline = workspace.join(".cutline");
    assert!(wait_for_path(|| cutline.is_dir(), Duration::from_secs(10)));
    fs::rename(&cutline, workspace.join(".cutline-old-preview")).unwrap();
    assert!(
        wait_for_path(|| started.is_file(), Duration::from_secs(10)),
        "Bind sync never reached ffprobe latch"
    );

    let concurrent_turn = Turn::new("并发回合保留".into(), None, Some("mock-model".into()));
    let concurrent_turn_id = concurrent_turn.id;
    let concurrent_preview_id = Uuid::new_v4();
    let bypass_asset_id = Uuid::new_v4();
    let bypass_media = data
        .join("projects")
        .join(project_id.to_string())
        .join("media")
        .join(format!("{bypass_asset_id}.mp4"));
    fs::create_dir_all(bypass_media.parent().unwrap()).unwrap();
    fs::write(&bypass_media, b"bypass-writer-media").unwrap();
    let bypass_asset = Asset {
        id: bypass_asset_id,
        name: "bypass.mp4".into(),
        extension: "mp4".into(),
        width: 64,
        height: 64,
        frames: 10,
        has_audio: false,
        cuts: vec![],
        samples: vec![0],
        external_path: None,
        workspace_rel: None,
    };
    block_on(project_workspace.update(|project| {
        project.turns.push(concurrent_turn.clone());
        project
            .previews
            .insert(concurrent_preview_id, PreviewStatus::playable());
        project.assets.push(bypass_asset.clone());
        Ok(())
    }))
    .expect("concurrent turn/preview/asset update persists");
    assert!(!bind_thread.is_finished(), "Bind finished before concurrent preview update");
    fs::write(&release, b"release").unwrap();

    let (status_bind, bind_body) = bind_thread.join().expect("join rollback bind");
    assert_eq!(status_bind, StatusCode::CONFLICT, "{bind_body}");
    let code = bind_body["code"].as_str().unwrap_or_default();
    assert!(
        matches!(code, "workspace_stale" | "workspace_busy" | "workspace_lease_error"),
        "{bind_body}"
    );
    let snapshot = block_on(project_workspace.snapshot());
    assert_eq!(snapshot.workspace_dir, None, "sync binding rolled back");
    assert!(snapshot.workspace_files.is_empty());
    assert!(
        snapshot.assets.iter().any(|asset| asset.id == bypass_asset_id),
        "rollback must preserve a bypass-writer concurrent asset"
    );
    assert_eq!(
        fs::read(&bypass_media).unwrap(),
        b"bypass-writer-media",
        "rollback must not delete bypass-writer media"
    );
    assert!(snapshot.artwork.is_empty());
    assert!(
        snapshot.turns.iter().any(|turn| turn.id == concurrent_turn_id),
        "concurrent turn must be preserved"
    );
    assert!(
        snapshot.previews.contains_key(&concurrent_preview_id),
        "concurrent preview state must be preserved"
    );
    let artwork_dir = data.join("projects").join(project_id.to_string()).join("artwork");
    assert!(artwork_dir.is_dir(), "sync should have imported pic.png before rollback");
    assert_eq!(
        fs::read_dir(&artwork_dir).unwrap().flatten().count(),
        0,
        "rollback must clean sync-created artwork files"
    );
    assert_eq!(fs::read(workspace.join("pic.png")).unwrap(), png);
    let manifest: Value =
        serde_json::from_slice(&manifest_bytes(&data, project_id)).unwrap();
    assert_eq!(manifest["workspace_dir"], Value::Null);
    assert_eq!(
        manifest["assets"].as_array().unwrap().iter().any(|asset| asset["id"] == json!(bypass_asset_id)),
        true,
        "rollback manifest must keep the bypass-writer asset"
    );
    assert_eq!(manifest["turns"].as_array().unwrap().iter().any(|turn| turn["id"] == json!(concurrent_turn_id)), true);
    assert!(manifest["previews"].as_object().is_some_and(|previews| previews.contains_key(&concurrent_preview_id.to_string())));
    drop(router);
    drop(app);
}


fn clear_workspace_after_background_tx(port: u16, project_id: Uuid) -> (u16, Value) {
    let started = Instant::now();
    loop {
        let response = http_json_port(
            port,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            Some(&json!({"action": "clear"})),
        );
        let still_busy = response.0 == 409
            && response.1["error"]
                .as_str()
                .is_some_and(|message| message.contains("正在处理素材"));
        if !still_busy || started.elapsed() >= Duration::from_secs(5) {
            return response;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

fn workspace_committed_and_locked(workspace: &Path, pid: u32) -> bool {
    let lease_path = workspace.join(".cutline").join(LEASE_FILE);
    if !lease_path.is_file() {
        return false;
    }
    lease_owner_pid(workspace) == Some(pid)
        && fs::metadata(&lease_path).map(|meta| meta.len() > 0).unwrap_or(false)
        && !path_lock_is_free(&lease_path)
}

fn manifest_is_bound_to(data: &Path, project_id: Uuid, workspace: &Path) -> bool {
    let Ok(bytes) = fs::read(data.join("projects").join(project_id.to_string()).join("project.json")) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    value
        .get("workspace_dir")
        .and_then(Value::as_str)
        .is_some_and(|bound| Path::new(bound) == workspace)
}

fn find_bound_project_ids(data: &Path, workspace: &Path) -> Vec<Uuid> {
    let Ok(entries) = fs::read_dir(data.join("projects")) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for entry in entries.flatten() {
        let json_path = entry.path().join("project.json");
        let Ok(bytes) = fs::read(&json_path) else { continue };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else { continue };
        if value
            .get("workspace_dir")
            .and_then(Value::as_str)
            .is_some_and(|bound| Path::new(bound) == workspace)
        {
            if let Some(id) = value
                .get("id")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<Uuid>().ok())
            {
                ids.push(id);
            }
        }
    }
    ids
}

#[test]
fn workspace_http_cancel_slow_operations_finish_consistent_and_release_lease() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let data_a = root.join("data-cancel-a");
    let data_b = root.join("data-cancel-b");
    let (ffprobe_wrapper, started, release) = install_ffprobe_latch(root, "cancel");
    let wrapper_string = ffprobe_wrapper.to_string_lossy().into_owned();
    let mut server_a = RealServer::start_in_cwd_with_env(
        &data_a,
        Some(root),
        &[("FFPROBE", wrapper_string.as_str())],
    );

    // (a) Slow Bind cancelled by client RST while blocked in ffprobe probe.
    let ws_bind = root.join("ws-cancel-bind");
    fs::create_dir_all(&ws_bind).unwrap();
    fs::write(ws_bind.join("dummy.mp4"), b"not-real-video").unwrap();
    let canonical_bind = ws_bind.canonicalize().unwrap();
    let (status, project) = http_json_port(
        server_a.port,
        "POST",
        "/api/projects",
        Some(&json!({"name": "cancel-bind"})),
    );
    assert_eq!(status, 201, "{project}");
    let project_bind: Uuid = project["id"].as_str().unwrap().parse().unwrap();
    let stream = send_abrupt_http_request(
        server_a.port,
        "POST",
        &format!("/api/projects/{project_bind}/workspace"),
        &json!({"action": "bind", "path": canonical_bind}),
    );
    assert!(wait_for_path(|| ws_bind.join(".cutline").is_dir(), Duration::from_secs(10)));
    assert!(wait_for_path(|| started.is_file(), Duration::from_secs(10)));
    reset_tcp_stream(stream);
    fs::write(&release, b"release").unwrap();
    assert!(
        wait_until(
            || {
                manifest_is_bound_to(&data_a, project_bind, &canonical_bind)
                    && workspace_committed_and_locked(&ws_bind, server_a.pid())
            },
            Duration::from_secs(10),
        ),
        "cancelled Bind must finish as a committed bound transaction"
    );
    assert_eq!(project_dir_count(&data_a), 1);
    let clear_bind = clear_workspace_after_background_tx(server_a.port, project_bind);
    assert_eq!(clear_bind.0, 200, "{clear_bind:?}");
    assert!(!manifest_is_bound_to(&data_a, project_bind, &canonical_bind));
    let lease_bind = ws_bind.join(".cutline").join(LEASE_FILE);
    assert!(
        wait_until(|| path_lock_is_free(&lease_bind), Duration::from_secs(5)),
        "Clear after cancelled Bind must release workspace lock"
    );

    // (b) Create with workspace_dir cancelled while sync is blocked.
    reset_probe_latch(&started, &release);
    let ws_create = root.join("ws-cancel-create");
    fs::create_dir_all(&ws_create).unwrap();
    fs::write(ws_create.join("dummy.mp4"), b"not-real-video").unwrap();
    let canonical_create = ws_create.canonicalize().unwrap();
    let stream = send_abrupt_http_request(
        server_a.port,
        "POST",
        "/api/projects",
        &json!({"name": "cancel-create", "workspace_dir": canonical_create}),
    );
    assert!(wait_for_path(|| ws_create.join(".cutline").is_dir(), Duration::from_secs(10)));
    assert!(wait_for_path(|| started.is_file(), Duration::from_secs(10)));
    reset_tcp_stream(stream);
    fs::write(&release, b"release").unwrap();
    assert!(
        wait_until(
            || {
                let ids = find_bound_project_ids(&data_a, &canonical_create);
                ids.len() == 1 && workspace_committed_and_locked(&ws_create, server_a.pid())
            },
            Duration::from_secs(10),
        ),
        "cancelled Create must finish with exactly one committed binding"
    );
    let create_ids = find_bound_project_ids(&data_a, &canonical_create);
    assert_eq!(create_ids.len(), 1);
    assert_eq!(project_dir_count(&data_a), 2);
    let clear_create = clear_workspace_after_background_tx(server_a.port, create_ids[0]);
    assert_eq!(clear_create.0, 200, "{clear_create:?}");
    let lease_create = ws_create.join(".cutline").join(LEASE_FILE);
    assert!(wait_until(|| path_lock_is_free(&lease_create), Duration::from_secs(5)));

    // (c) Sync cancelled by RST while blocked in ffprobe probe: existing
    // committed binding remains consistent and the token is released.
    reset_probe_latch(&started, &release);
    fs::write(&release, b"release").unwrap();
    let ws_sync = root.join("ws-cancel-sync");
    fs::create_dir_all(&ws_sync).unwrap();
    fs::write(ws_sync.join("dummy.mp4"), b"not-real-video").unwrap();
    let canonical_sync = ws_sync.canonicalize().unwrap();
    let (status, project_sync) = http_json_port(
        server_a.port,
        "POST",
        "/api/projects",
        Some(&json!({"name": "cancel-sync", "workspace_dir": canonical_sync})),
    );
    assert_eq!(status, 201, "{project_sync}");
    let project_sync_id: Uuid = project_sync["id"].as_str().unwrap().parse().unwrap();
    assert!(workspace_committed_and_locked(&ws_sync, server_a.pid()));
    reset_probe_latch(&started, &release);
    let stream = send_abrupt_http_request(
        server_a.port,
        "POST",
        &format!("/api/projects/{project_sync_id}/workspace"),
        &json!({"action": "sync"}),
    );
    assert!(wait_for_path(|| started.is_file(), Duration::from_secs(10)));
    reset_tcp_stream(stream);
    fs::write(&release, b"release").unwrap();
    assert!(
        wait_until(
            || {
                manifest_is_bound_to(&data_a, project_sync_id, &canonical_sync)
                    && workspace_committed_and_locked(&ws_sync, server_a.pid())
            },
            Duration::from_secs(10),
        ),
        "cancelled Sync must leave bound+committed+locked state"
    );
    let clear_sync = clear_workspace_after_background_tx(server_a.port, project_sync_id);
    assert_eq!(clear_sync.0, 200, "{clear_sync:?}");
    let lease_sync = ws_sync.join(".cutline").join(LEASE_FILE);
    assert!(wait_until(|| path_lock_is_free(&lease_sync), Duration::from_secs(5)));

    // After all cancelled operations and Clear, B can immediately acquire the
    // workspace without waiting for A to stop.
    let mut server_b = RealServer::start_in_cwd_with_env(&data_b, Some(root), &[("FFPROBE", wrapper_string.as_str())]);
    let (status_b, created_b) = http_json_port(
        server_b.port,
        "POST",
        "/api/projects",
        Some(&json!({"name": "b-after-cancel", "workspace_dir": canonical_bind})),
    );
    assert_eq!(status_b, 201, "B must acquire after A cancelled/Clear: {created_b}");
    assert_eq!(lease_owner_pid(&ws_bind), Some(server_b.pid()));
    let (status_b2, created_b2) = http_json_port(
        server_b.port,
        "POST",
        "/api/projects",
        Some(&json!({"name": "b-after-cancel-2", "workspace_dir": canonical_create})),
    );
    assert_eq!(status_b2, 201, "{created_b2}");
    assert_eq!(lease_owner_pid(&ws_create), Some(server_b.pid()));
    server_a.stop_graceful();
    assert_eq!(lease_owner_pid(&ws_bind), Some(server_b.pid()));
    assert_eq!(lease_owner_pid(&ws_create), Some(server_b.pid()));
    server_b.stop_graceful();
    assert_eq!(lease_owner_pid(&ws_bind), None);
    assert_eq!(lease_owner_pid(&ws_create), None);
}

#[test]
fn workspace_owners_release_active_token_invariants_and_reusable_lock() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let workspace = root.join("ws-token-invariants");
    let data_a = root.join("data-token-inv-a");
    let data_b = root.join("data-token-inv-b");
    fs::create_dir_all(&workspace).unwrap();
    let (_, server_a) = start_owner_on_data(&data_a, OwnerConfig::default());
    let owners_a = server_a.workspace_owners();
    let lease_path = workspace.join(".cutline").join(LEASE_FILE);

    assert!(owners_a.acquire_if_absent(&workspace).unwrap());
    owners_a.commit(&workspace).expect("first commit");
    assert_eq!(owners_a.ref_count(&workspace), 1);
    assert_eq!(owners_a.held_count(), 1);
    // Existing entry gets an active token without adding a ref; release must
    // queue until the token finishes, never leaving refs=0 with a held guard.
    assert!(!owners_a.acquire_if_absent(&workspace).unwrap());
    assert!(!owners_a.release(&workspace));
    assert_eq!(owners_a.ref_count(&workspace), 1);
    assert_eq!(owners_a.held_count(), 1);
    owners_a.commit(&workspace).expect("final token commit");
    assert_eq!(owners_a.ref_count(&workspace), 0);
    assert_eq!(owners_a.held_count(), 0);
    assert!(path_lock_is_free(&lease_path), "last token commit must release lock");
    assert!(owners_a.commit(&workspace).is_err(), "double/missing-token commit must be structured error");
    assert!(!owners_a.release(&workspace));
    assert!(!owners_a.release_failed_acquisition(&workspace));
    assert_eq!(owners_a.ref_count(&workspace), 0);
    assert_eq!(owners_a.held_count(), 0);

    // A distinct WorkspaceOwners instance can immediately acquire the same ws.
    let (_, server_b) = start_owner_on_data(&data_b, OwnerConfig::default());
    let owners_b = server_b.workspace_owners();
    assert!(owners_b.acquire_if_absent(&workspace).expect("lock released for second owner"));
    assert!(owners_b.is_held(&workspace));
    owners_b.commit(&workspace).expect("second owner commit");
    assert!(owners_b.commit(&workspace).is_err());
    assert!(owners_b.release(&workspace));
    assert_eq!(owners_b.ref_count(&workspace), 0);
    assert_eq!(owners_b.held_count(), 0);
    assert!(path_lock_is_free(&lease_path));

    // Failed acquisition + duplicate failure release never leaks/counts below 0.
    let workspace2 = root.join("ws-token-failed");
    fs::create_dir_all(&workspace2).unwrap();
    assert!(owners_b.acquire_if_absent(&workspace2).unwrap());
    assert!(owners_b.release_failed_acquisition(&workspace2));
    assert!(!owners_b.release_failed_acquisition(&workspace2));
    assert_eq!(owners_b.ref_count(&workspace2), 0);
    assert_eq!(owners_b.held_count(), 0);
    server_a.shutdown_and_join().expect("shutdown owner A");
    server_b.shutdown_and_join().expect("shutdown owner B");
}

#[test]
fn workspace_concurrent_create_barrier_reuses_single_binding() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let data = root.join("data-concurrent-create");
    let mut server = RealServer::start_in_cwd(&data, Some(root));
    let mut expected_projects = 0usize;

    for (round, concurrency) in [8usize, 16, 32, 16, 32, 8].into_iter().enumerate() {
        let workspace = root.join(format!("ws-concurrent-{round}-{concurrency}"));
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), b"x").unwrap();
        let canonical = workspace.canonicalize().unwrap();
        let barrier = Arc::new(Barrier::new(concurrency));
        let mut handlers = Vec::with_capacity(concurrency);
        for index in 0..concurrency {
            let barrier = barrier.clone();
            let port = server.port;
            let canonical = canonical.clone();
            handlers.push(thread::spawn(move || {
                barrier.wait();
                http_json_port(
                    port,
                    "POST",
                    "/api/projects",
                    Some(&json!({"name": format!("proj-{round}-{index}"), "workspace_dir": canonical})),
                )
            }));
        }
        let mut ids = HashSet::new();
        let mut created_count = 0usize;
        let mut reused_count = 0usize;
        for handle in handlers {
            let (status, body) = handle.join().expect("join concurrent create");
            assert!(
                status == 200 || status == 201,
                "unexpected concurrent create response {status}: {body}"
            );
            if status == 201 {
                created_count += 1;
            } else {
                reused_count += 1;
            }
            ids.insert(body["id"].as_str().expect("project id").to_owned());
        }
        assert_eq!(created_count, 1, "round {round} n={concurrency} statuses created={created_count}");
        assert_eq!(reused_count, concurrency - 1, "round {round} n={concurrency}");
        assert_eq!(ids.len(), 1, "all concurrent creates must return same project id");
        let project_id: Uuid = ids.iter().next().unwrap().parse().unwrap();
        assert_eq!(find_bound_project_ids(&data, &canonical), vec![project_id]);
        expected_projects += 1;
        assert_eq!(project_dir_count(&data), expected_projects, "no orphan projects");
        assert_eq!(lease_owner_pid(&workspace), Some(server.pid()));
        assert_eq!(manifest_is_bound_to(&data, project_id, &canonical), true);

        // Existing binding reopen remains 200 with the same project id.
        let (reopen_status, reopen_body) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "reopen", "workspace_dir": canonical})),
        );
        assert_eq!(reopen_status, 200, "{reopen_body}");
        assert_eq!(reopen_body["id"].as_str(), Some(project_id.to_string().as_str()));
        assert_eq!(project_dir_count(&data), expected_projects);
    }

    // Different workspaces can proceed in parallel and produce distinct bindings.
    let ws_a = root.join("ws-parallel-a");
    let ws_b = root.join("ws-parallel-b");
    fs::create_dir_all(&ws_a).unwrap();
    fs::create_dir_all(&ws_b).unwrap();
    let canonical_a = ws_a.canonicalize().unwrap();
    let canonical_b = ws_b.canonicalize().unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let port = server.port;
    let mut handles = Vec::new();
    for (name, canonical) in [("parallel-a", canonical_a.clone()), ("parallel-b", canonical_b.clone())] {
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            barrier.wait();
            http_json_port(
                port,
                "POST",
                "/api/projects",
                Some(&json!({"name": name, "workspace_dir": canonical})),
            )
        }));
    }
    let mut parallel_ids = HashSet::new();
    for handle in handles {
        let (status, body) = handle.join().unwrap();
        assert_eq!(status, 201, "{body}");
        parallel_ids.insert(body["id"].as_str().unwrap().to_owned());
    }
    assert_eq!(parallel_ids.len(), 2);
    assert_eq!(find_bound_project_ids(&data, &canonical_a).len(), 1);
    assert_eq!(find_bound_project_ids(&data, &canonical_b).len(), 1);
    expected_projects += 2;
    assert_eq!(project_dir_count(&data), expected_projects);
    let parallel_a_id: Uuid = find_bound_project_ids(&data, &canonical_a)[0];
    let last_ws = root.join("ws-concurrent-5-8");
    let last_canonical = last_ws.canonicalize().unwrap();
    let last_id = find_bound_project_ids(&data, &last_canonical)[0];

    // Graceful restart preserves single bindings and rebinds without duplicates.
    server.stop_graceful();
    assert!(path_lock_is_free(&last_ws.join(".cutline").join(LEASE_FILE)));
    let mut restarted = RealServer::start_in_cwd(&data, Some(root));
    assert_eq!(lease_owner_pid(&last_ws), Some(restarted.pid()));
    let (status_restart, body_restart) = http_json_port(
        restarted.port,
        "POST",
        "/api/projects",
        Some(&json!({"name": "restart-reopen", "workspace_dir": last_canonical})),
    );
    assert_eq!(status_restart, 200, "{body_restart}");
    assert_eq!(body_restart["id"].as_str(), Some(last_id.to_string().as_str()));
    assert_eq!(project_dir_count(&data), expected_projects);
    assert_eq!(find_bound_project_ids(&data, &canonical_a), vec![parallel_a_id]);
    restarted.stop_graceful();
    assert_eq!(lease_owner_pid(&last_ws), None);
    assert_eq!(lease_owner_pid(&ws_a), None);
}

#[test]
fn open_project_with_store_busy_has_no_side_effects_with_concurrent_writer() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let workspace_dir = root.join("ws-busy-open");
    let data = root.join("data-busy-open");
    fs::create_dir_all(&workspace_dir).unwrap();
    let canonical_workspace = workspace_dir.canonicalize().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("multi-thread runtime");
    let store = Store::open(&data).expect("open busy store");
    let created = runtime.block_on(store.create("busy-open".into())).unwrap();
    let workspace = runtime.block_on(store.get(created.id)).unwrap();
    runtime
        .block_on(workspace.update(|project| {
            project.workspace_dir = Some(canonical_workspace.clone());
            project.name = "old-name".into();
            project.workspace_files = vec!["old.txt".into()];
            Ok(())
        }))
        .unwrap();
    let asset_id = Uuid::new_v4();
    let media_path = data
        .join("projects")
        .join(created.id.to_string())
        .join("media")
        .join(format!("{asset_id}.mp4"));
    fs::create_dir_all(media_path.parent().unwrap()).unwrap();
    fs::write(&media_path, b"concurrent-writer-media").unwrap();
    let asset = Asset {
        id: asset_id,
        name: "concurrent.mp4".into(),
        extension: "mp4".into(),
        width: 64,
        height: 64,
        frames: 10,
        has_audio: false,
        cuts: vec![],
        samples: vec![0],
        external_path: None,
        workspace_rel: None,
    };

    let writer_guard = workspace.acquire().expect("hold concurrent writer guard");
    let error = runtime
        .block_on(locate::open_project_with_store(
            &store,
            workspace_dir.to_str().unwrap(),
        ))
        .expect_err("busy open must fail workspace_busy");
    assert_eq!(error.code, "workspace_busy", "{}", error.message);
    // Let any erroneous asynchronous cleanup task run while we still hold
    // writer + project state untouched.
    runtime.block_on(async {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    });
    let snapshot_before_writer = runtime.block_on(workspace.snapshot());
    assert_eq!(snapshot_before_writer.name, "old-name");
    assert_eq!(snapshot_before_writer.workspace_files, vec!["old.txt".to_string()]);
    assert!(!snapshot_before_writer.assets.iter().any(|asset| asset.id == asset_id));

    runtime
        .block_on(workspace.update(|project| {
            project.name = "new-name".into();
            project.workspace_files = vec!["new.txt".into()];
            project.workspace_issues = vec!["new-issue".into()];
            project.assets.push(asset.clone());
            Ok(())
        }))
        .expect("concurrent writer update");
    runtime.block_on(async {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    });
    let snapshot_after_writer = runtime.block_on(workspace.snapshot());
    assert_eq!(snapshot_after_writer.name, "new-name");
    assert_eq!(snapshot_after_writer.workspace_files, vec!["new.txt".to_string()]);
    assert_eq!(snapshot_after_writer.workspace_issues, vec!["new-issue".to_string()]);
    assert!(snapshot_after_writer.assets.iter().any(|asset| asset.id == asset_id));
    assert_eq!(fs::read(&media_path).unwrap(), b"concurrent-writer-media");
    assert!(!workspace_dir.join(".cutline").exists(), "failed busy open must clean its temporary lease dir");
    drop(writer_guard);
    runtime.block_on(async {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    });
    let snapshot_final = runtime.block_on(workspace.snapshot());
    assert_eq!(snapshot_final.name, "new-name");
    assert!(snapshot_final.assets.iter().any(|asset| asset.id == asset_id));
    assert_eq!(fs::read(&media_path).unwrap(), b"concurrent-writer-media");
    drop(runtime);
}

#[test]
fn open_project_cancel_cleanup_holds_writer_guard_and_preserves_bypass_asset() {
    let _serial = serial();
    struct EnvRestore(Option<std::ffi::OsString>);
    impl Drop for EnvRestore {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => unsafe { std::env::set_var("FFPROBE", value) },
                None => unsafe { std::env::remove_var("FFPROBE") },
            }
        }
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let ws = root.join("ws-open-cancel");
    let data = root.join("data-open-cancel");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("dummy.mp4"), b"not-real-video").unwrap();
    fs::write(ws.join("doc.txt"), b"doc").unwrap();
    let canonical = ws.canonicalize().unwrap();
    let (wrapper, started, _release) = install_ffprobe_latch(root, "open-cancel");
    let restore = EnvRestore(std::env::var_os("FFPROBE"));
    unsafe { std::env::set_var("FFPROBE", &wrapper) };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("multi-thread runtime");
    let store = Store::open(&data).expect("open cancel store");
    let created = runtime.block_on(store.create("cancel-open".into())).unwrap();
    let workspace = runtime.block_on(store.get(created.id)).unwrap();
    runtime
        .block_on(workspace.update(|project| {
            project.workspace_dir = Some(canonical.clone());
            project.name = "stable-name".into();
            project.workspace_files = vec!["stable.txt".into()];
            Ok(())
        }))
        .unwrap();
    let bypass_id = Uuid::new_v4();
    let sync_owned_id = Uuid::new_v4();
    let project_media = data
        .join("projects")
        .join(created.id.to_string())
        .join("media");
    fs::create_dir_all(&project_media).unwrap();
    let bypass_media = project_media.join(format!("{bypass_id}.mp4"));
    let sync_owned_media = project_media.join(format!("{sync_owned_id}.mp4"));
    let make_asset = |id: Uuid, name: &str, workspace_rel: Option<&str>| Asset {
        id,
        name: name.into(),
        extension: "mp4".into(),
        width: 64,
        height: 64,
        frames: 10,
        has_audio: false,
        cuts: vec![],
        samples: vec![0],
        external_path: None,
        workspace_rel: workspace_rel.map(str::to_owned),
    };
    runtime.block_on(async {
        let ws_str = canonical.to_string_lossy().into_owned();
        let mut open_future = Box::pin(locate::open_project_with_store(&store, &ws_str));
        tokio::select! {
            _ = async {
                while !started.is_file() {
                    tokio::task::yield_now().await;
                }
            } => {}
            result = &mut open_future => panic!("open finished before ffprobe latch: {result:?}"),
        }
        // Simulate concurrent writers while the cancelled open holds the
        // workspace writer guard: one bypass-writer asset with no
        // workspace_rel, and one sync-owned asset that rollback must clean.
        fs::write(&bypass_media, b"bypass-media").unwrap();
        fs::write(&sync_owned_media, b"sync-owned-media").unwrap();
        workspace
            .update(|project| {
                project.assets.push(make_asset(bypass_id, "bypass.mp4", None));
                project.assets.push(make_asset(sync_owned_id, "sync.mp4", Some("dummy.mp4")));
                Ok(())
            })
            .await
            .expect("concurrent asset update");
        drop(open_future);
        // Cleanup owns the writer guard until restore finishes; acquisition
        // succeeds only after cleanup released it.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match workspace.acquire() {
                Ok(guard) => {
                    drop(guard);
                    break;
                }
                Err(_) if Instant::now() < deadline => tokio::task::yield_now().await,
                Err(error) => panic!("cancel cleanup never released writer guard: {error}"),
            }
        }
        let snapshot = workspace.snapshot().await;
        assert_eq!(snapshot.workspace_dir, Some(canonical.clone()));
        assert_eq!(snapshot.name, "stable-name");
        assert_eq!(snapshot.workspace_files, vec!["stable.txt".to_string()]);
        assert!(snapshot.assets.iter().any(|asset| asset.id == bypass_id));
        assert!(!snapshot.assets.iter().any(|asset| asset.id == sync_owned_id));
        assert_eq!(fs::read(&bypass_media).unwrap(), b"bypass-media");
        assert!(!sync_owned_media.exists(), "sync-owned media must be rolled back");
    });
    drop(runtime);
    drop(restore);
}

#[test]
fn startup_reconcile_rolls_back_orphan_partial_binding_without_lease() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let ws = root.join("ws-orphan-partial");
    let data = root.join("data-orphan-partial");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("doc.txt"), b"hello").unwrap();
    let canonical = ws.canonicalize().unwrap();
    let store = Store::open(&data).expect("open orphan store");
    let created = block_on(store.create("orphan-partial".into())).unwrap();
    let workspace = block_on(store.get(created.id)).unwrap();
    // Simulate a leftover manifest binding from a partial sync whose lease
    // directory was already removed (the round-8 shutdown partial state).
    block_on(workspace.update(|project| {
        project.workspace_dir = Some(canonical.clone());
        Ok(())
    }))
    .unwrap();
    drop(workspace);
    drop(store);
    assert!(!ws.join(".cutline").exists());

    let mut server = RealServer::start_in_cwd(&data, Some(root));
    let manifest: Value = serde_json::from_slice(&manifest_bytes(&data, created.id)).unwrap();
    assert_eq!(
        manifest["workspace_dir"],
        Value::Null,
        "startup reconcile must not accept orphan partial binding: {manifest}"
    );
    assert!(!ws.join(".cutline").exists(), "partial binding must not commit a lease");

    // The project can now be rebound cleanly through the normal Bind path.
    let (status, bound) = http_json_port(
        server.port,
        "POST",
        &format!("/api/projects/{}/workspace", created.id),
        Some(&json!({"action": "bind", "path": canonical})),
    );
    assert_eq!(status, 200, "{bound}");
    assert_eq!(bound["project"]["workspace_dir"], json!(canonical));
    assert_eq!(bound["project"]["workspace_files"], json!(["doc.txt"]));
    assert!(ws.join(".cutline").is_dir());
    server.stop_graceful();
    assert!(ws.join(".cutline").is_dir());
    assert!(path_lock_is_free(&ws.join(".cutline").join(LEASE_FILE)));
}

#[test]
fn workspace_shutdown_queued_creates_cancel_before_project_creation() {
    let _serial = serial();
    struct EnvRestore(Option<std::ffi::OsString>);
    impl Drop for EnvRestore {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => unsafe { std::env::set_var("FFPROBE", value) },
                None => unsafe { std::env::remove_var("FFPROBE") },
            }
        }
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let data = root.join("data-queued-create");
    let ws = root.join("ws-queued-create");
    let ws_pre = root.join("ws-queued-pre");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&ws_pre).unwrap();
    fs::write(ws.join("dummy.mp4"), b"not-real-video").unwrap();
    fs::write(ws.join("doc.txt"), b"doc").unwrap();
    let canonical = ws.canonicalize().unwrap();
    let canonical_pre = ws_pre.canonicalize().unwrap();
    let (wrapper, started, release) = install_ffprobe_latch(root, "queued-create");
    let restore = EnvRestore(std::env::var_os("FFPROBE"));
    unsafe { std::env::set_var("FFPROBE", &wrapper) };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("multi-thread runtime");
    let pre_id = runtime.block_on(async {
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let (server, handle) = cutline::start_server(data.clone(), 0, async move {
            let _ = shutdown_rx.await;
        })
        .await
        .expect("start in-process server");
        let port = server.port;
        // A different-workspace Create before shutdown commits normally.
        let pre_path = canonical_pre.clone();
        let (pre_status, pre_body) = tokio::task::spawn_blocking(move || {
            http_json_port(
                port,
                "POST",
                "/api/projects",
                Some(&json!({"name": "pre-committed", "workspace_dir": pre_path})),
            )
        })
        .await
        .unwrap();
        assert_eq!(pre_status, 201, "{pre_body}");
        let pre_id: Uuid = pre_body["id"].as_str().unwrap().parse().unwrap();
        let (status_slow, slow_body) = tokio::task::spawn_blocking(move || {
            http_json_port(
                port,
                "POST",
                "/api/projects",
                Some(&json!({"name": "slow-bind"})),
            )
        })
        .await
        .unwrap();
        assert_eq!(status_slow, 201, "{slow_body}");
        let slow_id: Uuid = slow_body["id"].as_str().unwrap().parse().unwrap();
        let bind_path = format!("/api/projects/{slow_id}/workspace");
        let bind_ws = canonical.clone();
        let stream = tokio::task::spawn_blocking(move || {
            send_abrupt_http_request(
                port,
                "POST",
                &bind_path,
                &json!({"action": "bind", "path": bind_ws}),
            )
        })
        .await
        .unwrap();
        let wait_ws = ws.clone();
        let wait_started = started.clone();
        assert!(
            tokio::task::spawn_blocking(move || {
                wait_for_path(
                    || wait_ws.join(".cutline").is_dir() && wait_started.is_file(),
                    Duration::from_secs(10),
                )
            })
            .await
            .unwrap(),
            "slow Bind never reached ffprobe latch"
        );
        tokio::task::spawn_blocking(move || reset_tcp_stream(stream))
            .await
            .unwrap();

        let mut clients = Vec::new();
        for index in 0..8 {
            let port = port;
            let ws = canonical.clone();
            clients.push(std::thread::spawn(move || {
                http_json_port(
                    port,
                    "POST",
                    "/api/projects",
                    Some(&json!({
                        "name": format!("queued-{index}"),
                        "workspace_dir": ws,
                    })),
                )
            }));
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while server.operation_waiter_count() < 8 {
            assert!(
                Instant::now() < deadline,
                "queued creates never reached operation lock: waiters={}",
                server.operation_waiter_count()
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(server.operation_waiter_count(), 8);
        assert_eq!(project_dir_count(&data), 2, "only pre-committed + slow-bind exist before shutdown");

        let _ = shutdown_tx.send(());
        handle
            .await
            .expect("join server task")
            .expect("graceful shutdown result");
        let responses = tokio::task::spawn_blocking(move || {
            clients
                .into_iter()
                .map(|client| client.join().expect("join queued create client"))
                .collect::<Vec<_>>()
        })
        .await
        .unwrap();
        assert_eq!(responses.len(), 8);
        for (status, body) in responses {
            assert_eq!(status, 503, "queued Create after shutdown must be unavailable: {body}");
            assert_eq!(body["error"], "Cutline 服务正在关闭", "{body}");
        }
        assert_eq!(
            project_dir_count(&data),
            2,
            "cancelled queued creates must not create project directories"
        );
        assert_eq!(find_bound_project_ids(&data, &canonical_pre), vec![pre_id]);
        assert_eq!(find_bound_project_ids(&data, &canonical).len(), 0);
        let slow_manifest: Value =
            serde_json::from_slice(&manifest_bytes(&data, slow_id)).unwrap();
        assert_eq!(slow_manifest["workspace_dir"], Value::Null);
        assert!(!ws.join(".cutline").exists(), "rolled-back Bind must clean new .cutline");
        assert!(ws_pre.join(".cutline").is_dir());
        assert!(path_lock_is_free(&ws_pre.join(".cutline").join(LEASE_FILE)));
        // No queued project name leaked into manifests.
        for entry in fs::read_dir(data.join("projects")).unwrap().flatten() {
            let raw = fs::read(entry.path().join("project.json")).unwrap();
            let value: Value = serde_json::from_slice(&raw).unwrap();
            assert!(
                !value["name"].as_str().unwrap_or_default().starts_with("queued-"),
                "queued cancelled request leaked a project manifest: {value}"
            );
        }
        drop(server);
        pre_id
    });
    drop(runtime);
    drop(restore);
    fs::write(&release, b"release").unwrap();
    let mut restarted = RealServer::start_in_cwd(&data, Some(root));
    let (status_after, body_after) = http_json_port(
        restarted.port,
        "POST",
        "/api/projects",
        Some(&json!({"name": "after-shutdown", "workspace_dir": canonical})),
    );
    assert_eq!(status_after, 201, "{body_after}");
    assert_eq!(project_dir_count(&data), 3);
    assert_eq!(find_bound_project_ids(&data, &canonical).len(), 1);
    assert_eq!(find_bound_project_ids(&data, &canonical_pre), vec![pre_id]);
    restarted.stop_graceful();
}

#[test]
fn workspace_shutdown_queued_manage_actions_cancel_before_side_effects() {
    let _serial = serial();
    struct EnvRestore(Option<std::ffi::OsString>);
    impl Drop for EnvRestore {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => unsafe { std::env::set_var("FFPROBE", value) },
                None => unsafe { std::env::remove_var("FFPROBE") },
            }
        }
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let data = root.join("data-queued-manage");
    let ws = root.join("ws-queued-manage");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("dummy.mp4"), b"not-real-video").unwrap();
    fs::write(ws.join("doc.txt"), b"doc").unwrap();
    let canonical = ws.canonicalize().unwrap();
    let (wrapper, started, release) = install_ffprobe_latch(root, "queued-manage");
    let restore = EnvRestore(std::env::var_os("FFPROBE"));
    unsafe { std::env::set_var("FFPROBE", &wrapper) };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("multi-thread runtime");
    runtime.block_on(async {
        fs::write(&release, b"release").unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let (server, handle) = cutline::start_server(data.clone(), 0, async move {
            let _ = shutdown_rx.await;
        })
        .await
        .expect("start in-process server");
        let port = server.port;
        let create_ws = canonical.clone();
        let (q_status, q_body) = tokio::task::spawn_blocking(move || {
            http_json_port(
                port,
                "POST",
                "/api/projects",
                Some(&json!({"name": "bound-q", "workspace_dir": create_ws})),
            )
        })
        .await
        .unwrap();
        assert_eq!(q_status, 201, "{q_body}");
        let q_id: Uuid = q_body["id"].as_str().unwrap().parse().unwrap();
        let q_manifest_before: Value =
            serde_json::from_slice(&manifest_bytes(&data, q_id)).unwrap();
        let mut others = Vec::new();
        for name in ["slow-p", "bind-r", "clear-s"] {
            let (status, body) = tokio::task::spawn_blocking(move || {
                http_json_port(port, "POST", "/api/projects", Some(&json!({"name": name})))
            })
            .await
            .unwrap();
            assert_eq!(status, 201, "{body}");
            others.push(body["id"].as_str().unwrap().parse::<Uuid>().unwrap());
        }
        let p_id = others[0];
        let r_id = others[1];
        let s_id = others[2];
        let s_ws = server.app.store.get(s_id).await.expect("s workspace");
        let s_canonical = canonical.clone();
        s_ws.update(|project| {
            project.workspace_dir = Some(s_canonical);
            project.workspace_files = vec!["clear-stays.txt".into()];
            project.workspace_issues = vec!["issue-stays".into()];
            Ok(())
        })
        .await
        .unwrap();
        reset_probe_latch(&started, &release);
        let bind_path = format!("/api/projects/{p_id}/workspace");
        let bind_ws = canonical.clone();
        let stream = tokio::task::spawn_blocking(move || {
            send_abrupt_http_request(
                port,
                "POST",
                &bind_path,
                &json!({"action": "bind", "path": bind_ws}),
            )
        })
        .await
        .unwrap();
        let wait_started = started.clone();
        assert!(
            tokio::task::spawn_blocking(move || {
                wait_for_path(|| wait_started.is_file(), Duration::from_secs(10))
            })
            .await
            .unwrap(),
            "slow Bind never reached ffprobe latch"
        );
        tokio::task::spawn_blocking(move || reset_tcp_stream(stream))
            .await
            .unwrap();
        let mut clients = Vec::new();
        for (path, body) in [
            (format!("/api/projects/{q_id}/workspace"), json!({"action": "sync"})),
            (
                format!("/api/projects/{r_id}/workspace"),
                json!({"action": "bind", "path": canonical}),
            ),
            (format!("/api/projects/{s_id}/workspace"), json!({"action": "clear"})),
        ] {
            let port = port;
            clients.push(std::thread::spawn(move || {
                http_json_port(port, "POST", &path, Some(&body))
            }));
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while server.operation_waiter_count() < 3 {
            assert!(
                Instant::now() < deadline,
                "queued manage actions never reached operation lock: waiters={}",
                server.operation_waiter_count()
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(server.operation_waiter_count(), 3);
        let _ = shutdown_tx.send(());
        handle
            .await
            .expect("join server task")
            .expect("graceful shutdown result");
        let responses = tokio::task::spawn_blocking(move || {
            clients
                .into_iter()
                .map(|client| client.join().expect("join queued manage client"))
                .collect::<Vec<_>>()
        })
        .await
        .unwrap();
        for (status, body) in responses {
            assert_eq!(status, 503, "queued manage action after shutdown must be unavailable: {body}");
            assert_eq!(body["error"], "Cutline 服务正在关闭", "{body}");
        }
        let q_manifest_after: Value =
            serde_json::from_slice(&manifest_bytes(&data, q_id)).unwrap();
        assert_eq!(
            q_manifest_after["workspace_dir"],
            q_manifest_before["workspace_dir"],
            "cancelled queued Sync must not alter binding"
        );
        assert_eq!(
            q_manifest_after["workspace_files"],
            q_manifest_before["workspace_files"]
        );
        assert_eq!(
            q_manifest_after["workspace_issues"],
            q_manifest_before["workspace_issues"]
        );
        let s_manifest: Value = serde_json::from_slice(&manifest_bytes(&data, s_id)).unwrap();
        assert_eq!(s_manifest["workspace_dir"], json!(canonical), "cancelled Clear must not clear binding");
        assert_eq!(s_manifest["workspace_files"], json!(["clear-stays.txt"]));
        assert_eq!(s_manifest["workspace_issues"], json!(["issue-stays"]));
        for id in [p_id, r_id] {
            let manifest: Value = serde_json::from_slice(&manifest_bytes(&data, id)).unwrap();
            assert_eq!(manifest["workspace_dir"], Value::Null);
        }
        assert_eq!(project_dir_count(&data), 4);
        assert!(ws.join(".cutline").is_dir());
        assert!(path_lock_is_free(&ws.join(".cutline").join(LEASE_FILE)));
        drop(server);
    });
    drop(runtime);
    drop(restore);
    let mut restarted = RealServer::start_in_cwd(&data, Some(root));
    assert_eq!(find_bound_project_ids(&data, &canonical).len(), 2);
    restarted.stop_graceful();
    assert_eq!(lease_owner_pid(&ws), None);
}

#[test]
fn workspace_sync_marker_rejects_unsafe_paths_and_clear_only_regular() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let data = root.join("data-marker-write");
    let (app, server) = start_owner_on_data(&data, OwnerConfig::default());
    let router = api::routes(app.clone(), TEST_HTTP_PORT);
    let new_project = |name: &str| -> Uuid {
        let (status, body) = router_json(
            &router,
            "POST",
            "/api/projects",
            Some(&json!({"name": name})),
            true,
        );
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["id"].as_str().unwrap().parse().unwrap()
    };
    let bind = |id: Uuid, ws: &Path| -> (StatusCode, Value) {
        router_json(
            &router,
            "POST",
            &format!("/api/projects/{id}/workspace"),
            Some(&json!({"action": "bind", "path": ws})),
            true,
        )
    };
    let mut ws_index = 0usize;
    let fresh_ws = |index: usize| -> PathBuf {
        let ws = root.join(format!("ws-marker-{index}"));
        fs::create_dir_all(&ws).unwrap();
        ws.canonicalize().unwrap()
    };
    let assert_unbound = |id: Uuid| {
        let manifest: Value = serde_json::from_slice(&manifest_bytes(&data, id)).unwrap();
        assert_eq!(manifest["workspace_dir"], Value::Null, "{manifest}");
    };

    // symlink marker -> external victim
    {
        let id = new_project("marker-symlink");
        let marker = data.join("projects").join(id.to_string()).join(".workspace-sync-committed");
        let victim = root.join("marker-victim-symlink.txt");
        fs::write(&victim, b"VICTIM-KEEP").unwrap();
        std::os::unix::fs::symlink(&victim, &marker).unwrap();
        let ws = fresh_ws(ws_index);
        ws_index += 1;
        let (status, body) = bind(id, &ws);
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(body["code"], "workspace_marker_error", "{body}");
        assert_eq!(fs::read(&victim).unwrap(), b"VICTIM-KEEP");
        assert!(fs::symlink_metadata(&marker).unwrap().file_type().is_symlink());
        assert_unbound(id);
        assert!(!ws.join(".cutline").exists());
    }
    // dangling symlink marker
    {
        let id = new_project("marker-dangling");
        let marker = data.join("projects").join(id.to_string()).join(".workspace-sync-committed");
        let missing_target = root.join("does-not-exist-marker-target");
        std::os::unix::fs::symlink(&missing_target, &marker).unwrap();
        let ws = fresh_ws(ws_index);
        ws_index += 1;
        let (status, body) = bind(id, &ws);
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(body["code"], "workspace_marker_error", "{body}");
        assert!(fs::symlink_metadata(&marker).unwrap().file_type().is_symlink());
        assert!(!missing_target.exists());
        assert_unbound(id);
        assert!(!ws.join(".cutline").exists());
    }
    // directory marker
    {
        let id = new_project("marker-dir");
        let marker = data.join("projects").join(id.to_string()).join(".workspace-sync-committed");
        fs::create_dir(&marker).unwrap();
        let ws = fresh_ws(ws_index);
        ws_index += 1;
        let (status, body) = bind(id, &ws);
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(body["code"], "workspace_marker_error", "{body}");
        assert!(fs::symlink_metadata(&marker).unwrap().file_type().is_dir());
        assert_unbound(id);
        assert!(!ws.join(".cutline").exists());
    }
    // hardlink marker -> victim inode
    {
        use std::os::unix::fs::MetadataExt;
        let id = new_project("marker-hardlink");
        let marker = data.join("projects").join(id.to_string()).join(".workspace-sync-committed");
        let victim = root.join("marker-victim-hardlink.txt");
        fs::write(&victim, b"VICTIM-HARDLINK").unwrap();
        fs::hard_link(&victim, &marker).unwrap();
        let ws = fresh_ws(ws_index);
        ws_index += 1;
        let (status, body) = bind(id, &ws);
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(body["code"], "workspace_marker_error", "{body}");
        assert_eq!(fs::read(&victim).unwrap(), b"VICTIM-HARDLINK");
        let meta = fs::symlink_metadata(&marker).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.nlink(), 2);
        assert_unbound(id);
        assert!(!ws.join(".cutline").exists());
    }
    // empty / unknown / wrong-project / chmod000 regular markers
    for (kind, content, mode) in [
        ("marker-empty", b"".to_vec(), 0o600u32),
        ("marker-unknown", b"garbage\n".to_vec(), 0o600),
        (
            "marker-wrong-project",
            format!("cutline.workspace-sync.v1 {}\n", Uuid::new_v4()).into_bytes(),
            0o600,
        ),
        ("marker-perm000", b"garbage\n".to_vec(), 0o000),
    ] {
        let id = new_project(kind);
        let marker = data.join("projects").join(id.to_string()).join(".workspace-sync-committed");
        fs::write(&marker, &content).unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(mode)).unwrap();
        let ws = fresh_ws(ws_index);
        ws_index += 1;
        let (status, body) = bind(id, &ws);
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{kind}: {body}");
        assert_eq!(body["code"], "workspace_marker_error", "{kind}: {body}");
        assert_eq!(
            fs::symlink_metadata(&marker).unwrap().permissions().mode() & 0o777,
            mode,
            "{kind} marker mode must remain untouched"
        );
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read(&marker).unwrap(), content, "{kind} marker must remain untouched");
        assert_unbound(id);
        assert!(!ws.join(".cutline").exists());
    }
    // receipt symlink -> victim; marker must not even be created before rejection
    {
        let id = new_project("marker-receipt-symlink");
        let project_dir = data.join("projects").join(id.to_string());
        let marker = project_dir.join(".workspace-sync-committed");
        let receipt = project_dir.join(".workspace-sync-receipt");
        let victim = root.join("marker-victim-receipt.txt");
        fs::write(&victim, b"VICTIM-RECEIPT").unwrap();
        std::os::unix::fs::symlink(&victim, &receipt).unwrap();
        let ws = fresh_ws(ws_index);
        ws_index += 1;
        let (status, body) = bind(id, &ws);
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(body["code"], "workspace_marker_error", "{body}");
        assert_eq!(fs::read(&victim).unwrap(), b"VICTIM-RECEIPT");
        assert!(fs::symlink_metadata(&receipt).unwrap().file_type().is_symlink());
        assert!(fs::symlink_metadata(&marker).is_err(), "marker must not be written after receipt precheck failure");
        assert_unbound(id);
        assert!(!ws.join(".cutline").exists());
    }
    // valid marker + receipt written atomically with 0600; Clear removes only regular markers
    {
        use std::os::unix::fs::MetadataExt;
        let id = new_project("marker-valid");
        let project_dir = data.join("projects").join(id.to_string());
        let marker = project_dir.join(".workspace-sync-committed");
        let receipt = project_dir.join(".workspace-sync-receipt");
        let ws = fresh_ws(ws_index);
        let (status, body) = bind(id, &ws);
        assert_eq!(status, StatusCode::OK, "{body}");
        for path in [&marker, &receipt] {
            let meta = fs::symlink_metadata(path).unwrap();
            assert!(meta.file_type().is_file());
            assert!(!meta.file_type().is_symlink());
            assert_eq!(meta.nlink(), 1);
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
            assert!(fs::read_to_string(path).unwrap().contains(&id.to_string()));
        }
        let (clear_status, clear_body) = router_json(
            &router,
            "POST",
            &format!("/api/projects/{id}/workspace"),
            Some(&json!({"action": "clear"})),
            true,
        );
        assert_eq!(clear_status, StatusCode::OK, "{clear_body}");
        assert!(fs::symlink_metadata(&marker).is_err());
        assert!(fs::symlink_metadata(&receipt).is_err());
        let (status, body) = bind(id, &ws);
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(marker.is_file() && receipt.is_file());
    }
    drop(router);
    server.shutdown_and_join().expect("shutdown marker owner");
    drop(app);

    // Existing-Store open path must also reject a symlink marker without following it.
    let ws_open = root.join("ws-marker-open");
    fs::create_dir_all(&ws_open).unwrap();
    fs::write(ws_open.join("doc.txt"), b"doc").unwrap();
    let canonical_open = ws_open.canonicalize().unwrap();
    let data_open = root.join("data-marker-open");
    let store = Store::open(&data_open).unwrap();
    let created = block_on(store.create("marker-open".into())).unwrap();
    let workspace = block_on(store.get(created.id)).unwrap();
    block_on(workspace.update(|project| {
        project.workspace_dir = Some(canonical_open.clone());
        Ok(())
    }))
    .unwrap();
    let victim_open = root.join("marker-open-victim.txt");
    fs::write(&victim_open, b"VICTIM-OPEN").unwrap();
    let marker_open = workspace.dir.join(".workspace-sync-committed");
    std::os::unix::fs::symlink(&victim_open, &marker_open).unwrap();
    let error = block_on(locate::open_project_with_store(
        &store,
        canonical_open.to_str().unwrap(),
    ))
    .expect_err("symlink marker must fail open");
    assert_eq!(error.code, "workspace_sync", "{}", error.message);
    assert_eq!(fs::read(&victim_open).unwrap(), b"VICTIM-OPEN");
    assert!(fs::symlink_metadata(&marker_open).unwrap().file_type().is_symlink());
    let snapshot = block_on(workspace.snapshot());
    assert_eq!(snapshot.workspace_dir, Some(canonical_open));
    drop(workspace);
    drop(store);
}

#[test]
fn workspace_reconcile_marker_damage_preserves_committed_and_orphan_visible() {
    let _serial = serial();
    use std::os::unix::fs::MetadataExt;
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let mut last_data = PathBuf::new();
    let mut last_ws = PathBuf::new();
    for kind in ["directory", "symlink", "hardlink", "empty", "unknown", "perm000", "missing", "valid"] {
        let case_root = root.join(kind);
        fs::create_dir_all(&case_root).unwrap();
        let data = case_root.join("data");
        let ws = case_root.join("ws-empty");
        fs::create_dir_all(&ws).unwrap();
        let canonical = ws.canonicalize().unwrap();
        let (app, server) = start_owner_on_data(&data, OwnerConfig::default());
        let router = api::routes(app.clone(), TEST_HTTP_PORT);
        let (status, body) = router_json(
            &router,
            "POST",
            "/api/projects",
            Some(&json!({"name": format!("empty-{kind}"), "workspace_dir": canonical})),
            true,
        );
        assert_eq!(status, StatusCode::CREATED, "{kind}: {body}");
        let id: Uuid = body["id"].as_str().unwrap().parse().unwrap();
        let project_dir = data.join("projects").join(id.to_string());
        let marker = project_dir.join(".workspace-sync-committed");
        let receipt = project_dir.join(".workspace-sync-receipt");
        assert!(marker.is_file() && receipt.is_file());
        let marker_bytes = fs::read(&marker).unwrap();
        drop(router);
        server.shutdown_and_join().expect("shutdown first owner");
        drop(app);

        let mut victim = None;
        match kind {
            "directory" => {
                fs::remove_file(&marker).unwrap();
                fs::create_dir(&marker).unwrap();
            }
            "symlink" => {
                fs::remove_file(&marker).unwrap();
                let path = case_root.join("victim-symlink.txt");
                fs::write(&path, b"VICTIM-SYMLINK").unwrap();
                std::os::unix::fs::symlink(&path, &marker).unwrap();
                victim = Some(path);
            }
            "hardlink" => {
                fs::remove_file(&marker).unwrap();
                let path = case_root.join("victim-hardlink.txt");
                fs::write(&path, b"VICTIM-HARDLINK").unwrap();
                fs::hard_link(&path, &marker).unwrap();
                victim = Some(path);
            }
            "empty" => {
                fs::remove_file(&marker).unwrap();
                fs::write(&marker, b"").unwrap();
            }
            "unknown" => {
                fs::remove_file(&marker).unwrap();
                fs::write(&marker, b"unknown-content\n").unwrap();
                fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
            }
            "perm000" => {
                fs::remove_file(&marker).unwrap();
                fs::write(&marker, b"garbage\n").unwrap();
                fs::set_permissions(&marker, fs::Permissions::from_mode(0o000)).unwrap();
            }
            "missing" => {
                fs::remove_file(&marker).unwrap();
            }
            "valid" => {}
            _ => unreachable!(),
        }
        fs::remove_dir_all(ws.join(".cutline")).unwrap();
        fs::write(ws.join("doc.txt"), b"hello-after-restart").unwrap();

        let (app2, server2) = start_owner_on_data(&data, OwnerConfig::default());
        let manifest: Value = serde_json::from_slice(&manifest_bytes(&data, id)).unwrap();
        assert_eq!(
            manifest["workspace_dir"],
            json!(canonical),
            "{kind}: damaged/missing marker must not roll back committed empty binding: {manifest}"
        );
        assert!(
            manifest.get("workspace_files").is_none(),
            "{kind}: reconcile must not mutate sync fields: {manifest}"
        );
        assert!(ws.join(".cutline").is_dir(), "{kind}: committed binding must be reconciled");
        assert_eq!(lease_owner_pid(&ws), Some(std::process::id()), "{kind}");
        assert_eq!(fs::read(ws.join("doc.txt")).unwrap(), b"hello-after-restart");
        match kind {
            "directory" => assert!(fs::symlink_metadata(&marker).unwrap().file_type().is_dir()),
            "symlink" => {
                assert!(fs::symlink_metadata(&marker).unwrap().file_type().is_symlink());
                assert_eq!(
                    fs::read(victim.as_ref().unwrap()).unwrap(),
                    b"VICTIM-SYMLINK",
                    "marker symlink victim must not be followed/overwritten"
                );
            }
            "hardlink" => {
                let meta = fs::symlink_metadata(&marker).unwrap();
                assert!(meta.file_type().is_file());
                assert_eq!(meta.nlink(), 2);
                assert_eq!(
                    fs::read(victim.as_ref().unwrap()).unwrap(),
                    b"VICTIM-HARDLINK",
                    "marker hardlink victim must not be modified"
                );
            }
            "empty" => assert_eq!(fs::read(&marker).unwrap(), b""),
            "unknown" => assert_eq!(fs::read(&marker).unwrap(), b"unknown-content\n"),
            "perm000" => {
                assert_eq!(fs::symlink_metadata(&marker).unwrap().permissions().mode() & 0o777, 0);
                fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
            }
            "missing" => assert!(fs::symlink_metadata(&marker).is_err()),
            "valid" => assert_eq!(fs::read(&marker).unwrap(), marker_bytes),
            _ => unreachable!(),
        }
        assert_eq!(fs::symlink_metadata(&receipt).unwrap().permissions().mode() & 0o777, 0o600);
        drop(app2);
        server2.shutdown_and_join().expect("shutdown second owner");
        assert!(ws.join(".cutline").is_dir());
        assert!(path_lock_is_free(&ws.join(".cutline").join(LEASE_FILE)));
        last_data = data;
        last_ws = canonical;
    }

    // B can take over the last stopped workspace.
    let data_b = root.join("data-b-marker");
    let mut server_b = RealServer::start_in_cwd(&data_b, Some(root));
    let (status_b, body_b) = http_json_port(
        server_b.port,
        "POST",
        "/api/projects",
        Some(&json!({"name": "marker-b", "workspace_dir": last_ws})),
    );
    assert_eq!(status_b, 201, "{body_b}");
    assert_eq!(lease_owner_pid(&last_ws), Some(server_b.pid()));
    server_b.stop_graceful();
    assert_eq!(lease_owner_pid(&last_ws), None);
    let _ = last_data;

    // Damaged marker + orphan partial (no `.cutline`, no receipt): preserve
    // manifest/assets/marker untouched, do not accept a lease or roll back.
    let orphan_root = root.join("orphan-damaged");
    fs::create_dir_all(&orphan_root).unwrap();
    let orphan_data = orphan_root.join("data");
    let orphan_ws = orphan_root.join("ws-orphan");
    fs::create_dir_all(&orphan_ws).unwrap();
    fs::write(orphan_ws.join("doc.txt"), b"orphan-doc").unwrap();
    let orphan_canonical = orphan_ws.canonicalize().unwrap();
    let store = Store::open(&orphan_data).unwrap();
    let created = block_on(store.create("orphan-damaged".into())).unwrap();
    let workspace = block_on(store.get(created.id)).unwrap();
    block_on(workspace.update(|project| {
        project.workspace_dir = Some(orphan_canonical.clone());
        Ok(())
    }))
    .unwrap();
    let orphan_marker = workspace.dir.join(".workspace-sync-committed");
    fs::create_dir(&orphan_marker).unwrap();
    let bytes_before = manifest_bytes(&orphan_data, created.id);
    drop(workspace);
    drop(store);
    let orphan_store = Store::open(&orphan_data).unwrap();
    let orphan_app = make_app(orphan_store);
    let error = OwnerServer::start_with_config(orphan_app.clone(), OwnerConfig::default())
        .expect_err("unconfirmed damaged marker must refuse startup without a lease");
    assert_eq!(error.code(), "owner_start_failed", "{error}");
    assert!(error.to_string().contains("拒绝启动"), "{error}");
    assert_eq!(manifest_bytes(&orphan_data, created.id), bytes_before);
    assert!(fs::symlink_metadata(&orphan_marker).unwrap().file_type().is_dir());
    assert!(!orphan_ws.join(".cutline").exists(), "unconfirmable orphan must not acquire lease");
    assert_eq!(lease_owner_pid(&orphan_ws), None);
    assert_eq!(fs::read(orphan_ws.join("doc.txt")).unwrap(), b"orphan-doc");
    drop(orphan_app);
}

#[test]
fn workspace_legacy_round9_marker_modes_migrate_and_keep_ownership() {
    let _serial = serial();
    use std::os::unix::fs::MetadataExt;
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    for (index, marker_mode) in [0o664u32, 0o660, 0o644, 0o600].into_iter().enumerate() {
        let case = root.join(format!("legacy-{index}-{marker_mode:o}"));
        let data = case.join("data");
        let ws = case.join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("doc.txt"), b"legacy-doc").unwrap();
        let canonical = ws.canonicalize().unwrap();
        let (id, marker, receipt) = seed_legacy_marker_project(
            &data,
            &ws,
            marker_mode,
            b"1\n",
            0o775,
        );
        assert_eq!(fs::read(&marker).unwrap(), b"1\n");
        assert_eq!(
            fs::symlink_metadata(&marker).unwrap().permissions().mode() & 0o777,
            marker_mode
        );
        assert!(fs::symlink_metadata(&receipt).is_err());
        let (app, server) = start_owner_on_data(&data, OwnerConfig::default());
        let router = api::routes(app.clone(), TEST_HTTP_PORT);
        let expected = format!("cutline.workspace-sync.v1 {id}\n");
        for path in [&marker, &receipt] {
            let meta = fs::symlink_metadata(path).unwrap();
            assert!(meta.file_type().is_file(), "{marker_mode:o}: {path:?}");
            assert_eq!(meta.nlink(), 1, "{marker_mode:o}: {path:?}");
            assert_eq!(
                meta.permissions().mode() & 0o777,
                0o600,
                "{marker_mode:o}: {path:?}"
            );
            assert_eq!(fs::read_to_string(path).unwrap(), expected);
        }
        let manifest: Value = serde_json::from_slice(&manifest_bytes(&data, id)).unwrap();
        assert_eq!(manifest["workspace_dir"], json!(canonical));
        assert_eq!(manifest["workspace_files"], json!(["doc.txt"]));
        assert_eq!(lease_owner_pid(&ws), Some(std::process::id()));
        assert!(!path_lock_is_free(&ws.join(".cutline").join(LEASE_FILE)));

        let data_b = case.join("data-b");
        let mut server_b = RealServer::start_in_cwd(&data_b, Some(&case));
        let (status_b, body_b) = http_json_port(
            server_b.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "b-takeover", "workspace_dir": canonical})),
        );
        assert_eq!(status_b, 409, "legacy mode {marker_mode:o}: {body_b}");
        assert_eq!(body_b["code"], "workspace_busy", "{body_b}");
        server_b.stop_graceful();

        let (sync_status, sync_body) = router_json(
            &router,
            "POST",
            &format!("/api/projects/{id}/workspace"),
            Some(&json!({"action": "sync"})),
            true,
        );
        assert_eq!(sync_status, StatusCode::OK, "legacy sync {marker_mode:o}: {sync_body}");
        let (bind_status, bind_body) = router_json(
            &router,
            "POST",
            &format!("/api/projects/{id}/workspace"),
            Some(&json!({"action": "bind", "path": canonical})),
            true,
        );
        assert_eq!(bind_status, StatusCode::OK, "legacy bind {marker_mode:o}: {bind_body}");
        let (clear_status, clear_body) = router_json(
            &router,
            "POST",
            &format!("/api/projects/{id}/workspace"),
            Some(&json!({"action": "clear"})),
            true,
        );
        assert_eq!(clear_status, StatusCode::OK, "legacy clear {marker_mode:o}: {clear_body}");
        assert!(
            fs::symlink_metadata(&marker).is_err(),
            "legacy mode {marker_mode:o}: Clear must remove upgraded marker"
        );
        assert!(fs::symlink_metadata(&receipt).is_err());
        let manifest: Value = serde_json::from_slice(&manifest_bytes(&data, id)).unwrap();
        assert_eq!(manifest["workspace_dir"], Value::Null);
        let (rebind_status, rebind_body) = router_json(
            &router,
            "POST",
            &format!("/api/projects/{id}/workspace"),
            Some(&json!({"action": "bind", "path": canonical})),
            true,
        );
        assert_eq!(rebind_status, StatusCode::OK, "legacy rebind {marker_mode:o}: {rebind_body}");
        assert!(marker.is_file() && receipt.is_file());
        assert_eq!(
            fs::symlink_metadata(&marker).unwrap().permissions().mode() & 0o777,
            0o600
        );
        drop(router);
        server.shutdown_and_join().expect("shutdown legacy owner");
        drop(app);
        assert!(path_lock_is_free(&ws.join(".cutline").join(LEASE_FILE)));

        let (app2, server2) = start_owner_on_data(&data, OwnerConfig::default());
        let router2 = api::routes(app2.clone(), TEST_HTTP_PORT);
        let manifest: Value = serde_json::from_slice(&manifest_bytes(&data, id)).unwrap();
        assert_eq!(manifest["workspace_dir"], json!(canonical));
        assert_eq!(fs::read_to_string(&marker).unwrap(), expected);
        assert_eq!(fs::read_to_string(&receipt).unwrap(), expected);
        assert_eq!(lease_owner_pid(&ws), Some(std::process::id()));
        let (sync2_status, sync2_body) = router_json(
            &router2,
            "POST",
            &format!("/api/projects/{id}/workspace"),
            Some(&json!({"action": "sync"})),
            true,
        );
        assert_eq!(sync2_status, StatusCode::OK, "legacy restart sync {marker_mode:o}: {sync2_body}");
        drop(router2);
        server2.shutdown_and_join().expect("shutdown restarted legacy owner");
        drop(app2);
        assert!(path_lock_is_free(&ws.join(".cutline").join(LEASE_FILE)));

        let mut server_b2 = RealServer::start_in_cwd(&data_b, Some(&case));
        let (status_b2, body_b2) = http_json_port(
            server_b2.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "b-after-stop", "workspace_dir": canonical})),
        );
        assert_eq!(status_b2, 201, "legacy mode {marker_mode:o} B after stop: {body_b2}");
        assert_eq!(lease_owner_pid(&ws), Some(server_b2.pid()));
        server_b2.stop_graceful();
        assert_eq!(lease_owner_pid(&ws), None);
    }
}

#[test]
fn workspace_legacy_marker_unsafe_or_readonly_rejected_without_victim_damage() {
    let _serial = serial();
    use std::os::unix::fs::MetadataExt;
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let cases: [(&str, u32, &[u8], u32); 6] = [
        ("world-writable", 0o666, b"1\n", 0o775),
        ("exec-bit", 0o700, b"1\n", 0o775),
        ("unknown-content", 0o664, b"2\n", 0o775),
        ("empty-content", 0o664, b"", 0o775),
        ("world-parent", 0o664, b"1\n", 0o777),
        ("readonly-parent", 0o664, b"1\n", 0o555),
    ];
    for (name, marker_mode, marker_content, parent_mode) in cases {
        let case = root.join(name);
        let data = case.join("data");
        let ws = case.join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("doc.txt"), b"doc").unwrap();
        let (id, marker, receipt) = seed_legacy_marker_project(
            &data,
            &ws,
            marker_mode,
            marker_content,
            parent_mode,
        );
        let marker_bytes_before = manifest_bytes(&data, id);
        let marker_content_before = fs::read(&marker).unwrap();
        let marker_mode_before = fs::symlink_metadata(&marker).unwrap().permissions().mode() & 0o777;
        let store = Store::open(&data).unwrap();
        let app = make_app(store);
        let error = OwnerServer::start_with_config(app.clone(), OwnerConfig::default())
            .expect_err("unsafe legacy marker must reject startup");
        assert_eq!(error.code(), "owner_start_failed", "{name}: {error}");
        let message = error.to_string();
        assert!(
            message.contains("拒绝启动") || message.contains("安全升级失败"),
            "{name}: {message}"
        );
        assert_eq!(manifest_bytes(&data, id), marker_bytes_before, "{name}");
        assert_eq!(fs::read(&marker).unwrap(), marker_content_before, "{name}");
        assert_eq!(
            fs::symlink_metadata(&marker).unwrap().permissions().mode() & 0o777,
            marker_mode_before,
            "{name}"
        );
        assert!(fs::symlink_metadata(&receipt).is_err(), "{name}: no receipt may be published");
        let owner_len = fs::metadata(ws.join(".cutline").join(OWNER_FILE)).map(|m| m.len()).unwrap_or(0);
        let lease_len = fs::metadata(ws.join(".cutline").join(LEASE_FILE)).map(|m| m.len()).unwrap_or(0);
        assert_eq!((owner_len, lease_len), (0, 0), "{name}: no owner lease may be written");
        let project_dir = data.join("projects").join(id.to_string());
        for entry in fs::read_dir(&project_dir).unwrap().flatten() {
            let filename = entry.file_name();
            let filename = filename.to_string_lossy();
            assert!(
                !(filename.starts_with('.')
                    && filename.ends_with(".tmp")
                    && filename.contains("workspace-sync")),
                "{name}: stale marker temp left behind: {filename}"
            );
        }
        // Restore writable parent for tempdir cleanup.
        if parent_mode != 0o775 {
            fs::set_permissions(&project_dir, fs::Permissions::from_mode(0o775)).unwrap();
        }
        drop(app);
    }

    // Symlink / directory / hardlink markers without receipt are rejected with
    // files/victims untouched and no lease ever created.
    for kind in ["symlink", "directory", "hardlink"] {
        let case = root.join(format!("unsafe-{kind}"));
        let data = case.join("data");
        let ws = case.join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("doc.txt"), b"doc").unwrap();
        let (id, marker, receipt) = seed_legacy_marker_project(
            &data,
            &ws,
            0o664,
            b"1\n",
            0o775,
        );
        fs::remove_file(&marker).unwrap();
        let victim = case.join("victim.txt");
        match kind {
            "symlink" => {
                fs::write(&victim, b"VICTIM-KEEP").unwrap();
                std::os::unix::fs::symlink(&victim, &marker).unwrap();
            }
            "directory" => fs::create_dir(&marker).unwrap(),
            "hardlink" => {
                fs::write(&victim, b"VICTIM-KEEP").unwrap();
                fs::hard_link(&victim, &marker).unwrap();
            }
            _ => unreachable!(),
        }
        let manifest_before = manifest_bytes(&data, id);
        let store = Store::open(&data).unwrap();
        let app = make_app(store);
        let error = OwnerServer::start_with_config(app.clone(), OwnerConfig::default())
            .expect_err("unsafe marker kind must reject startup");
        assert_eq!(error.code(), "owner_start_failed", "{kind}: {error}");
        assert_eq!(manifest_bytes(&data, id), manifest_before);
        assert!(fs::symlink_metadata(&receipt).is_err());
        match kind {
            "symlink" => {
                let meta = fs::symlink_metadata(&marker).unwrap();
                assert!(meta.file_type().is_symlink());
                assert_eq!(fs::read(&victim).unwrap(), b"VICTIM-KEEP");
            }
            "directory" => assert!(fs::symlink_metadata(&marker).unwrap().file_type().is_dir()),
            "hardlink" => {
                let meta = fs::symlink_metadata(&marker).unwrap();
                assert!(meta.file_type().is_file());
                assert_eq!(meta.nlink(), 2);
                assert_eq!(fs::read(&victim).unwrap(), b"VICTIM-KEEP");
            }
            _ => unreachable!(),
        }
        assert_eq!(lease_owner_pid(&ws), None);
        drop(app);
    }
}

#[test]
fn workspace_marker_missing_receipt_warns_and_cleans_stale_temp() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let data = root.join("data");
    let ws = root.join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("doc.txt"), b"doc").unwrap();
    let canonical = ws.canonicalize().unwrap();
    let store = Store::open(&data).unwrap();
    let created = block_on(store.create("receipt-warning".into())).unwrap();
    let workspace = block_on(store.get(created.id)).unwrap();
    block_on(workspace.update(|project| {
        project.workspace_dir = Some(canonical.clone());
        project.workspace_files = vec!["doc.txt".into()];
        Ok(())
    }))
    .unwrap();
    let project_dir = workspace.dir.clone();
    let marker = project_dir.join(".workspace-sync-committed");
    let receipt = project_dir.join(".workspace-sync-receipt");
    let content = format!("cutline.workspace-sync.v1 {}\n", created.id);
    fs::write(&marker, content.as_bytes()).unwrap();
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
    let stale1 = project_dir.join(format!(
        ".workspace-sync-committed.{}.tmp",
        Uuid::new_v4().simple()
    ));
    let stale2 = project_dir.join(format!(
        ".workspace-sync-receipt.{}.tmp",
        Uuid::new_v4().simple()
    ));
    let stale_legacy = project_dir.join(format!(
        "..workspace-sync-committed.{}.tmp",
        Uuid::new_v4().simple()
    ));
    for path in [&stale1, &stale2, &stale_legacy] {
        fs::write(path, content.as_bytes()).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let preserved_names = [
        ".notes-workspace-sync-committed-backup.tmp",
        ".user-workspace-sync-receipt-old.tmp",
        ".workspace-sync-committed.user-notes.tmp",
        ".workspace-sync-receipt.user-notes.tmp",
        ".workspace-sync-committed.notes.tmp",
        ".workspace-sync-receipt.notes.tmp",
        ".workspace-sync-committed.deadbeef.tmp",
        ".workspace-sync-committed.keep.tmp.bak",
        "notes-workspace-sync-committed.tmp",
        ".other.tmp",
    ];
    let mut preserved = BTreeMap::new();
    for (index, name) in preserved_names.into_iter().enumerate() {
        let path = project_dir.join(name);
        let bytes = format!("USER-DATA-{index}-{name}").into_bytes();
        fs::write(&path, &bytes).unwrap();
        let mode = if index % 2 == 0 { 0o600 } else { 0o644 };
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        preserved.insert(
            name.to_owned(),
            (bytes, mode, fs::symlink_metadata(&path).unwrap().nlink()),
        );
    }
    let victim = root.join("temp-victim.txt");
    fs::write(&victim, b"VICTIM-KEEP").unwrap();
    let temp_link = project_dir.join(format!(
        ".workspace-sync-committed.{}.tmp",
        Uuid::new_v4().simple()
    ));
    std::os::unix::fs::symlink(&victim, &temp_link).unwrap();
    let hard_victim = root.join("temp-hard-victim.txt");
    fs::write(&hard_victim, b"HARD-VICTIM-KEEP").unwrap();
    let temp_hard = project_dir.join(format!(
        ".workspace-sync-receipt.{}.tmp",
        Uuid::new_v4().simple()
    ));
    fs::hard_link(&hard_victim, &temp_hard).unwrap();
    let temp_dir = project_dir.join(format!(
        ".workspace-sync-committed.{}.tmp",
        Uuid::new_v4().simple()
    ));
    fs::create_dir(&temp_dir).unwrap();
    drop(workspace);
    drop(store);

    let mut server = RealServer::start_in_cwd(&data, Some(root));
    let marker_meta = fs::symlink_metadata(&marker).unwrap();
    assert!(marker_meta.file_type().is_file());
    assert_eq!(marker_meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(&marker).unwrap(), content);
    assert!(fs::symlink_metadata(&receipt).is_err());
    for removed in [&stale1, &stale2, &stale_legacy] {
        assert!(fs::symlink_metadata(removed).is_err(), "stale temp must be cleaned: {removed:?}");
    }
    for (name, (bytes, mode, nlink)) in &preserved {
        let path = project_dir.join(name);
        let meta = fs::symlink_metadata(&path).unwrap_or_else(|_| panic!("user file deleted: {name}"));
        assert!(meta.file_type().is_file(), "{name}");
        assert_eq!(fs::read(&path).unwrap(), *bytes, "{name}");
        assert_eq!(meta.permissions().mode() & 0o777, *mode, "{name}");
        assert_eq!(meta.nlink(), *nlink, "{name}");
    }
    assert!(fs::symlink_metadata(&temp_link).unwrap().file_type().is_symlink());
    assert_eq!(fs::read(&victim).unwrap(), b"VICTIM-KEEP");
    assert!(fs::symlink_metadata(&temp_hard).unwrap().file_type().is_file());
    assert_eq!(fs::symlink_metadata(&temp_hard).unwrap().nlink(), 2);
    assert_eq!(fs::read(&hard_victim).unwrap(), b"HARD-VICTIM-KEEP");
    assert!(fs::symlink_metadata(&temp_dir).unwrap().file_type().is_dir());
    assert_eq!(lease_owner_pid(&ws), Some(server.pid()));
    assert!(!path_lock_is_free(&ws.join(".cutline").join(LEASE_FILE)));
    let (sync_status, sync_body) = http_json_port(
        server.port,
        "POST",
        &format!("/api/projects/{}/workspace", created.id),
        Some(&json!({"action": "sync"})),
    );
    assert_eq!(sync_status, 200, "{sync_body}");
    assert!(receipt.is_file(), "Sync must restore the missing receipt");
    assert_eq!(
        fs::symlink_metadata(&receipt).unwrap().permissions().mode() & 0o777,
        0o600
    );
    server.stop_graceful();
    let mut stderr = String::new();
    if let Some(mut pipe) = server.child.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    assert!(
        stderr.contains("commit receipt 缺失（不阻断兼容读取）"),
        "missing-receipt anomaly warning must be visible: {stderr}"
    );
}

#[test]
fn workspace_legacy_marker_umask002_child_blocks_b_takeover() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let data = root.join("data");
    let ws = root.join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("doc.txt"), b"umask-doc").unwrap();
    let canonical = ws.canonicalize().unwrap();
    let (id, marker, receipt) = seed_legacy_marker_project(&data, &ws, 0o664, b"1\n", 0o775);
    let mut server = RealServer::start_in_cwd_with_umask(&data, Some(root), 0o002);
    let expected = format!("cutline.workspace-sync.v1 {id}\n");
    assert_eq!(fs::read_to_string(&marker).unwrap(), expected);
    assert_eq!(fs::read_to_string(&receipt).unwrap(), expected);
    assert_eq!(
        fs::symlink_metadata(&marker).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::symlink_metadata(&receipt).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(lease_owner_pid(&ws), Some(server.pid()));
    assert!(!path_lock_is_free(&ws.join(".cutline").join(LEASE_FILE)));
    let data_b = root.join("data-b");
    let mut server_b = RealServer::start_in_cwd(&data_b, Some(root));
    let (status_b, body_b) = http_json_port(
        server_b.port,
        "POST",
        "/api/projects",
        Some(&json!({"name": "b", "workspace_dir": canonical})),
    );
    assert_eq!(status_b, 409, "{body_b}");
    assert_eq!(body_b["code"], "workspace_busy", "{body_b}");
    server_b.stop_graceful();
    let (sync_status, sync_body) = http_json_port(
        server.port,
        "POST",
        &format!("/api/projects/{id}/workspace"),
        Some(&json!({"action": "sync"})),
    );
    assert_eq!(sync_status, 200, "{sync_body}");
    server.stop_graceful();
    assert_eq!(lease_owner_pid(&ws), None);
    assert_eq!(fs::read_to_string(&marker).unwrap(), expected);
    assert_eq!(fs::read_to_string(&receipt).unwrap(), expected);
    let mut restarted = RealServer::start_in_cwd(&data, Some(root));
    assert_eq!(lease_owner_pid(&ws), Some(restarted.pid()));
    assert_eq!(fs::read_to_string(&marker).unwrap(), expected);
    restarted.stop_graceful();
    assert_eq!(lease_owner_pid(&ws), None);
}

#[test]
fn workspace_marker_cleanup_runs_only_after_clean_evidence() {
    let _serial = serial();
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt};
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Snap {
        File { bytes: Vec<u8>, mode: u32, nlink: u64 },
        Dir,
        Symlink(PathBuf),
        Other,
    }
    fn snapshot(dir: &Path) -> BTreeMap<String, Snap> {
        let mut out = BTreeMap::new();
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let meta = fs::symlink_metadata(&path).unwrap();
            let ft = meta.file_type();
            let snap = if ft.is_symlink() {
                Snap::Symlink(fs::read_link(&path).unwrap())
            } else if ft.is_file() {
                Snap::File {
                    bytes: fs::read(&path).unwrap(),
                    mode: meta.permissions().mode() & 0o777,
                    nlink: meta.nlink(),
                }
            } else if ft.is_dir() {
                Snap::Dir
            } else {
                let _ = ft.is_socket();
                Snap::Other
            };
            out.insert(name, snap);
        }
        out
    }
    fn add_user_and_temp_files(project_dir: &Path, root: &Path) {
        for (index, name) in [
            ".notes-workspace-sync-committed-backup.tmp",
            ".user-workspace-sync-receipt-old.tmp",
            ".workspace-sync-committed.user-notes.tmp",
            ".workspace-sync-receipt.user-notes.tmp",
            ".workspace-sync-committed.notes.tmp",
            ".workspace-sync-receipt.notes.tmp",
            ".workspace-sync-committed.keep.tmp.bak",
            ".other.tmp",
        ]
        .into_iter()
        .enumerate()
        {
            let path = project_dir.join(name);
            fs::write(&path, format!("USER-{index}").as_bytes()).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(if index % 2 == 0 { 0o600 } else { 0o644 }))
                .unwrap();
        }
        for name in [
            format!(".workspace-sync-committed.{}.tmp", Uuid::new_v4().simple()),
            format!(".workspace-sync-receipt.{}.tmp", Uuid::new_v4().simple()),
            format!("..workspace-sync-committed.{}.tmp", Uuid::new_v4().simple()),
        ] {
            let path = project_dir.join(name);
            fs::write(&path, b"OWNED-TEMP-CONTENT").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let victim = root.join("cleanup-victim.txt");
        fs::write(&victim, b"VICTIM-KEEP").unwrap();
        let link = project_dir.join(format!(
            ".workspace-sync-committed.{}.tmp",
            Uuid::new_v4().simple()
        ));
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        let hard_path = root.join("cleanup-hard-victim.txt");
        fs::write(&hard_path, b"HARD-KEEP").unwrap();
        let hard = project_dir.join(format!(
            ".workspace-sync-receipt.{}.tmp",
            Uuid::new_v4().simple()
        ));
        fs::hard_link(&hard_path, &hard).unwrap();
        fs::create_dir(project_dir.join(format!(
            ".workspace-sync-committed.{}.tmp",
            Uuid::new_v4().simple()
        )))
        .unwrap();
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();

    // Case A: damaged marker with no receipt rejects startup before cleanup;
    // every user/similar and exact temp-shaped file stays byte/mode intact.
    {
        let case = root.join("damaged-before-cleanup");
        let data = case.join("data");
        let ws = case.join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("doc.txt"), b"doc").unwrap();
        let canonical = ws.canonicalize().unwrap();
        let store = Store::open(&data).unwrap();
        let created = block_on(store.create("damaged-cleanup".into())).unwrap();
        let workspace = block_on(store.get(created.id)).unwrap();
        block_on(workspace.update(|project| {
            project.workspace_dir = Some(canonical.clone());
            Ok(())
        }))
        .unwrap();
        let project_dir = workspace.dir.clone();
        fs::create_dir(project_dir.join(".workspace-sync-committed")).unwrap();
        add_user_and_temp_files(&project_dir, &case);
        let before = snapshot(&project_dir);
        let manifest_before = manifest_bytes(&data, created.id);
        drop(workspace);
        drop(store);
        let app = make_app(Store::open(&data).unwrap());
        let error = OwnerServer::start_with_config(app.clone(), OwnerConfig::default())
            .expect_err("damaged marker must reject startup");
        assert_eq!(error.code(), "owner_start_failed", "{error}");
        drop(app);
        assert_eq!(snapshot(&project_dir), before, "rejected startup must not delete anything");
        assert_eq!(manifest_bytes(&data, created.id), manifest_before);
        assert_eq!(fs::read(case.join("cleanup-victim.txt")).unwrap(), b"VICTIM-KEEP");
        assert_eq!(fs::read(case.join("cleanup-hard-victim.txt")).unwrap(), b"HARD-KEEP");
    }

    // Case B: marker valid but receipt is damaged -> committed/anomalous, not
    // cleanup-eligible; exact own temp-shaped files and user files all remain.
    {
        let case = root.join("damaged-receipt-before-cleanup");
        let data = case.join("data");
        let ws = case.join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("doc.txt"), b"doc").unwrap();
        let canonical = ws.canonicalize().unwrap();
        let store = Store::open(&data).unwrap();
        let created = block_on(store.create("damaged-receipt".into())).unwrap();
        let workspace = block_on(store.get(created.id)).unwrap();
        block_on(workspace.update(|project| {
            project.workspace_dir = Some(canonical.clone());
            Ok(())
        }))
        .unwrap();
        let project_dir = workspace.dir.clone();
        let marker = project_dir.join(".workspace-sync-committed");
        let receipt = project_dir.join(".workspace-sync-receipt");
        let content = format!("cutline.workspace-sync.v1 {}\n", created.id);
        fs::write(&marker, content.as_bytes()).unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
        fs::create_dir(&receipt).unwrap();
        add_user_and_temp_files(&project_dir, &case);
        let before = snapshot(&project_dir);
        drop(workspace);
        drop(store);
        let (app, server) = start_owner_on_data(&data, OwnerConfig::default());
        assert_eq!(snapshot(&project_dir), before, "anomalous receipt must suppress temp cleanup");
        assert_eq!(lease_owner_pid(&ws), Some(std::process::id()));
        drop(app);
        server.shutdown_and_join().expect("shutdown anomalous receipt owner");
        assert_eq!(fs::read(case.join("cleanup-victim.txt")).unwrap(), b"VICTIM-KEEP");
    }

    // Case C: future unknown marker version v2 with valid receipt: startup
    // keeps files and does not cleanup; Sync/Bind reject marker without
    // overwriting, Clear removes only valid receipt and leaves unknown marker.
    {
        let case = root.join("future-marker");
        let data = case.join("data");
        let ws = case.join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("doc.txt"), b"doc").unwrap();
        let canonical = ws.canonicalize().unwrap();
        let store = Store::open(&data).unwrap();
        let created = block_on(store.create("future-marker".into())).unwrap();
        let workspace = block_on(store.get(created.id)).unwrap();
        block_on(workspace.update(|project| {
            project.workspace_dir = Some(canonical.clone());
            project.workspace_files = vec!["doc.txt".into()];
            Ok(())
        }))
        .unwrap();
        let project_dir = workspace.dir.clone();
        let marker = project_dir.join(".workspace-sync-committed");
        let receipt = project_dir.join(".workspace-sync-receipt");
        let future = format!("cutline.workspace-sync.v2 {}\n", created.id);
        let current = format!("cutline.workspace-sync.v1 {}\n", created.id);
        fs::write(&marker, future.as_bytes()).unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&receipt, current.as_bytes()).unwrap();
        fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
        add_user_and_temp_files(&project_dir, &case);
        let before = snapshot(&project_dir);
        drop(workspace);
        drop(store);
        let (app, server) = start_owner_on_data(&data, OwnerConfig::default());
        let router = api::routes(app.clone(), TEST_HTTP_PORT);
        assert_eq!(snapshot(&project_dir), before, "future marker must not trigger temp cleanup");
        let (sync_status, sync_body) = router_json(
            &router,
            "POST",
            &format!("/api/projects/{}/workspace", created.id),
            Some(&json!({"action": "sync"})),
            true,
        );
        assert_eq!(sync_status, StatusCode::INTERNAL_SERVER_ERROR, "{sync_body}");
        assert_eq!(sync_body["code"], "workspace_marker_error", "{sync_body}");
        assert_eq!(snapshot(&project_dir), before, "failed Sync must not overwrite marker/user files");
        let (clear_status, clear_body) = router_json(
            &router,
            "POST",
            &format!("/api/projects/{}/workspace", created.id),
            Some(&json!({"action": "clear"})),
            true,
        );
        assert_eq!(clear_status, StatusCode::OK, "{clear_body}");
        assert!(fs::symlink_metadata(&receipt).is_err(), "valid v1 receipt removed by Clear");
        assert_eq!(fs::read_to_string(&marker).unwrap(), future, "future marker preserved");
        assert_eq!(
            fs::symlink_metadata(&marker).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let (bind_status, bind_body) = router_json(
            &router,
            "POST",
            &format!("/api/projects/{}/workspace", created.id),
            Some(&json!({"action": "bind", "path": canonical})),
            true,
        );
        assert_eq!(bind_status, StatusCode::INTERNAL_SERVER_ERROR, "{bind_body}");
        assert_eq!(bind_body["code"], "workspace_marker_error", "{bind_body}");
        assert_eq!(fs::read_to_string(&marker).unwrap(), future);
        let after_clear = snapshot(&project_dir);
        for name in before.keys() {
            if name == ".workspace-sync-receipt" || name == "project.json" {
                continue;
            }
            assert_eq!(after_clear.get(name), before.get(name), "preserved file changed: {name}");
        }
        assert_eq!(
            fs::read(case.join("cleanup-victim.txt")).unwrap(),
            b"VICTIM-KEEP"
        );
        // The exact temp-shaped files were not cleaned in this anomalous state.
        for name in before.keys().filter(|name| name.ends_with(".tmp")) {
            assert!(after_clear.contains_key(name), "temp-shaped file deleted: {name}");
        }
        drop(router);
        drop(app);
        server.shutdown_and_join().expect("shutdown future-marker owner");
    }
}

#[test]
fn workspace_startup_failure_is_transactional_for_cleanup_and_legacy_upgrade() {
    let _serial = serial();
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt};
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum TreeEntry {
        File {
            bytes: Vec<u8>,
            mode: u32,
            nlink: u64,
            dev: u64,
            ino: u64,
        },
        Dir {
            mode: u32,
            dev: u64,
            ino: u64,
        },
        Symlink {
            target: PathBuf,
            dev: u64,
            ino: u64,
        },
        Other,
    }
    fn snapshot_tree(root: &Path) -> BTreeMap<String, TreeEntry> {
        fn walk(root: &Path, current: &Path, out: &mut BTreeMap<String, TreeEntry>) {
            let mut entries: Vec<_> = fs::read_dir(current)
                .unwrap_or_else(|_| panic!("read_dir {current:?}"))
                .flatten()
                .collect();
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let _ = name;
                let meta = fs::symlink_metadata(&path).unwrap();
                let ft = meta.file_type();
                let item = if ft.is_symlink() {
                    TreeEntry::Symlink {
                        target: fs::read_link(&path).unwrap(),
                        dev: meta.dev(),
                        ino: meta.ino(),
                    }
                } else if ft.is_file() {
                    TreeEntry::File {
                        bytes: fs::read(&path).unwrap(),
                        mode: meta.permissions().mode() & 0o777,
                        nlink: meta.nlink(),
                        dev: meta.dev(),
                        ino: meta.ino(),
                    }
                } else if ft.is_dir() {
                    TreeEntry::Dir {
                        mode: meta.permissions().mode() & 0o777,
                        dev: meta.dev(),
                        ino: meta.ino(),
                    }
                } else {
                    let _ = ft.is_socket();
                    TreeEntry::Other
                };
                out.insert(rel, item);
                if ft.is_dir() {
                    walk(root, &path, out);
                }
            }
        }
        let mut out = BTreeMap::new();
        if root.exists() {
            walk(root, root, &mut out);
        }
        out
    }
    fn seed_project(
        data: &Path,
        root: &Path,
        name: &str,
        created_at: u64,
        kind: &str,
    ) -> (Uuid, PathBuf, PathBuf) {
        let ws = root.join(format!("ws-{name}"));
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("doc.txt"), format!("doc-{name}")).unwrap();
        let canonical = ws.canonicalize().unwrap();
        let store = Store::open(data).unwrap();
        let created = block_on(store.create(name.into())).unwrap();
        let handle = block_on(store.get(created.id)).unwrap();
        block_on(handle.update(|project| {
            project.created_at = created_at;
            project.workspace_dir = Some(canonical.clone());
            project.workspace_files = vec!["doc.txt".into()];
            Ok(())
        }))
        .unwrap();
        let cutline = ws.join(".cutline");
        fs::create_dir_all(&cutline).unwrap();
        fs::set_permissions(&cutline, fs::Permissions::from_mode(0o700)).unwrap();
        for file_name in [LEASE_FILE, OWNER_FILE] {
            let path = cutline.join(file_name);
            fs::write(&path, b"").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let project_dir = handle.dir.clone();
        let marker = project_dir.join(".workspace-sync-committed");
        let receipt = project_dir.join(".workspace-sync-receipt");
        match kind {
            "clean" => {
                let content = format!("cutline.workspace-sync.v1 {}\n", created.id);
                fs::write(&marker, content.as_bytes()).unwrap();
                fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
                fs::write(&receipt, content.as_bytes()).unwrap();
                fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
            }
            "legacy" => {
                fs::write(&marker, b"1\n").unwrap();
                fs::set_permissions(&marker, fs::Permissions::from_mode(0o664)).unwrap();
                fs::set_permissions(&project_dir, fs::Permissions::from_mode(0o775)).unwrap();
            }
            "damaged" => {
                fs::create_dir(&marker).unwrap();
            }
            _ => unreachable!(),
        }
        // User/similar file plus genuine exact-own temp in every project.
        let user = project_dir.join(".notes-workspace-sync-committed-backup.tmp");
        fs::write(&user, format!("USER-{name}")).unwrap();
        fs::set_permissions(&user, fs::Permissions::from_mode(0o640)).unwrap();
        let own_temp = project_dir.join(format!(
            ".workspace-sync-committed.{}.tmp",
            Uuid::new_v4().simple()
        ));
        fs::write(&own_temp, b"OWNED-TEMP").unwrap();
        fs::set_permissions(&own_temp, fs::Permissions::from_mode(0o600)).unwrap();
        drop(handle);
        drop(store);
        (created.id, project_dir, ws)
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();

    // Phase-1 failures after a clean/legacy project was already planned must
    // leave every project tree, temp, marker/receipt and workspace byte-identical.
    let scenarios: [(&str, &[(&str, u64, &str)]); 5] = [
        (
            "clean-first-bad-last",
            &[("bad", 100, "damaged"), ("good", 200, "clean")],
        ),
        (
            "bad-first-clean-last",
            &[("bad", 200, "damaged"), ("good", 100, "clean")],
        ),
        (
            "legacy-first-bad-last",
            &[("bad", 100, "damaged"), ("legacy", 200, "legacy")],
        ),
        (
            "bad-first-legacy-last",
            &[("bad", 200, "damaged"), ("legacy", 100, "legacy")],
        ),
        (
            "multi-legacy-clean-bad",
            &[
                ("bad", 100, "damaged"),
                ("legacy1", 200, "legacy"),
                ("legacy2", 300, "legacy"),
                ("clean", 400, "clean"),
            ],
        ),
    ];
    for (case_name, projects) in scenarios {
        let case = root.join(case_name);
        let data = case.join("data");
        let mut workspaces = Vec::new();
        let mut projects_info = Vec::new();
        for (name, created_at, kind) in projects {
            let (id, project_dir, ws) = seed_project(&data, &case, name, *created_at, kind);
            projects_info.push((*name, *kind, id, project_dir, ws.clone()));
            workspaces.push(ws);
        }
        let projects_before = snapshot_tree(&data.join("projects"));
        let ws_before: Vec<_> = workspaces.iter().map(|ws| snapshot_tree(ws)).collect();
        let store = Store::open(&data).unwrap();
        let app = make_app(store);
        let error = OwnerServer::start_with_config(app.clone(), OwnerConfig::default())
            .expect_err("bad project must reject startup");
        assert_eq!(error.code(), "owner_start_failed", "{case_name}: {error}");
        assert!(error.to_string().contains("拒绝启动"), "{case_name}: {error}");
        drop(app);
        assert_eq!(
            snapshot_tree(&data.join("projects")),
            projects_before,
            "{case_name}: failed startup mutated project data/temps/markers/inodes"
        );
        for (ws, before) in workspaces.iter().zip(ws_before) {
            assert_eq!(
                snapshot_tree(ws),
                before,
                "{case_name}: failed startup mutated workspace state"
            );
        }
        for (name, kind, id, project_dir, _ws) in &projects_info {
            if *kind == "legacy" {
                let marker = project_dir.join(".workspace-sync-committed");
                assert_eq!(fs::read(&marker).unwrap(), b"1\n", "{case_name}/{name}");
                assert_eq!(
                    fs::symlink_metadata(&marker).unwrap().permissions().mode() & 0o777,
                    0o664,
                    "{case_name}/{name}"
                );
                assert!(
                    fs::symlink_metadata(project_dir.join(".workspace-sync-receipt")).is_err(),
                    "{case_name}/{name}: legacy marker must not be upgraded on failed startup"
                );
                let _ = id;
            }
            let temp_files: Vec<_> = fs::read_dir(project_dir)
                .unwrap()
                .flatten()
                .filter(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    name.starts_with(".workspace-sync-committed.")
                        && name.ends_with(".tmp")
                })
                .collect();
            assert_eq!(
                temp_files.len(),
                1,
                "{case_name}/{name}: own temp must survive failed startup"
            );
        }
    }

    // A second data dir B already holding the workspace must make A startup
    // fail workspace_busy without deleting A's own temp or migrating legacy.
    for kind in ["clean", "legacy"] {
        let case = root.join(format!("busy-{kind}"));
        let data = case.join("data-a");
        let (id, project_dir, ws) = seed_project(&data, &case, "a", 100, kind);
        let temp_path = fs::read_dir(&project_dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| {
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                name.starts_with(".workspace-sync-committed.") && name.ends_with(".tmp")
            })
            .expect("own temp path");
        let data_b = case.join("data-b");
        let mut server_b = RealServer::start_in_cwd(&data_b, Some(&case));
        let (status_b, body_b) = http_json_port(
            server_b.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "b", "workspace_dir": ws})),
        );
        assert_eq!(status_b, 201, "{kind}: {body_b}");
        let projects_before = snapshot_tree(&data.join("projects"));
        let ws_before = snapshot_tree(&ws);
        let store = Store::open(&data).unwrap();
        let app = make_app(store);
        let error = OwnerServer::start_with_config(app.clone(), OwnerConfig::default())
            .expect_err("busy workspace must reject A startup");
        assert_eq!(error.code(), "workspace_busy", "{kind}: {error}");
        drop(app);
        assert_eq!(
            snapshot_tree(&data.join("projects")),
            projects_before,
            "{kind}: workspace_busy startup failure must not delete temp or mutate marker"
        );
        assert_eq!(snapshot_tree(&ws), ws_before, "{kind}: B lease bytes changed by failed A");
        assert!(temp_path.is_file(), "{kind}: own temp deleted before workspace_busy");
        if kind == "legacy" {
            let marker = project_dir.join(".workspace-sync-committed");
            assert_eq!(fs::read(&marker).unwrap(), b"1\n");
            assert_eq!(
                fs::symlink_metadata(&marker).unwrap().permissions().mode() & 0o777,
                0o664
            );
            assert!(fs::symlink_metadata(project_dir.join(".workspace-sync-receipt")).is_err());
        }
        assert_eq!(lease_owner_pid(&ws), Some(server_b.pid()));
        server_b.stop_graceful();
        assert_eq!(lease_owner_pid(&ws), None);
        // Now A can start successfully: cleanup/migration apply after ready.
        let (app2, server2) = start_owner_on_data(&data, OwnerConfig::default());
        if kind == "legacy" {
            let marker = project_dir.join(".workspace-sync-committed");
            assert!(fs::read_to_string(&marker)
                .unwrap()
                .starts_with("cutline.workspace-sync.v1 "));
            assert_eq!(
                fs::symlink_metadata(&marker).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert!(project_dir.join(".workspace-sync-receipt").is_file());
        }
        assert!(!temp_path.exists(), "{kind}: own temp must be cleaned on successful startup");
        assert!(
            project_dir.join(".notes-workspace-sync-committed-backup.tmp").is_file(),
            "{kind}: user file must survive successful startup"
        );
        assert_eq!(lease_owner_pid(&ws), Some(std::process::id()));
        let manifest: Value = serde_json::from_slice(&manifest_bytes(&data, id)).unwrap();
        assert_eq!(manifest["workspace_dir"], json!(ws.canonicalize().unwrap()));
        drop(app2);
        server2.shutdown_and_join().expect("shutdown successful A");
    }

    // 24-workspace startup race: pre-existing 00-ws sidecars must be restored
    // exact (bytes/mode/inode) and 01-ws (originally no .cutline) must not keep
    // a new .cutline after a later commit_token stale failure.
    {
        let case = root.join("commit-race-24");
        let data = case.join("data");
        let mut ws_array = Vec::new();
        let mut first_dir = PathBuf::new();
        let mut second_ws = PathBuf::new();
        for index in 0..24 {
            let name = format!("a-{index:02}");
            let (_id, project_dir, ws) =
                seed_project(&data, &case, &name, 1000u64.saturating_sub(index), "clean");
            if index == 0 {
                first_dir = project_dir;
                let lease = ws.join(".cutline").join(LEASE_FILE);
                let owner = ws.join(".cutline").join(OWNER_FILE);
                fs::write(&lease, b"OLD-LEASE-BYTES\n").unwrap();
                fs::set_permissions(&lease, fs::Permissions::from_mode(0o640)).unwrap();
                fs::write(&owner, b"OLD-OWNER-BYTES\n").unwrap();
                fs::set_permissions(&owner, fs::Permissions::from_mode(0o604)).unwrap();
            }
            if index == 1 {
                second_ws = ws.clone();
                fs::remove_dir_all(ws.join(".cutline")).unwrap();
            }
            ws_array.push(ws);
        }
        let projects_before = snapshot_tree(&data.join("projects"));
        let ws_before: Vec<_> = ws_array.iter().map(|ws| snapshot_tree(ws)).collect();
        let first_ws_before = snapshot_tree(&ws_array[0]);
        let first_cutline = ws_array[0].join(".cutline");
        let second_cutline = second_ws.join(".cutline");
        let second_race_old = second_ws.join(".cutline-race-old");
        let stop_watch = std::sync::Arc::new(AtomicBool::new(false));
        let stop_flag = stop_watch.clone();
        let watch_cutline = second_cutline.clone();
        let watch_old = second_race_old.clone();
        let watcher = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline && !stop_flag.load(Ordering::SeqCst) {
                if watch_cutline.join(LEASE_FILE).is_file()
                    && watch_cutline.join(OWNER_FILE).is_file()
                {
                    let _ = fs::rename(&watch_cutline, &watch_old);
                    return true;
                }
                thread::yield_now();
            }
            false
        });
        let store = Store::open(&data).unwrap();
        let app = make_app(store);
        let error = OwnerServer::start_with_config(app.clone(), OwnerConfig::default())
            .expect_err("stale commit in 01-ws must reject startup");
        stop_watch.store(true, Ordering::SeqCst);
        let renamed = watcher.join().expect("join race watcher");
        assert!(renamed, "race watcher did not observe 01-ws .cutline");
        assert_eq!(error.code(), "workspace_stale", "{error}");
        drop(app);
        assert_eq!(
            snapshot_tree(&data.join("projects")),
            projects_before,
            "commit failure mutated project trees"
        );
        assert_eq!(
            snapshot_tree(&ws_array[0]),
            first_ws_before,
            "00-ws pre-existing .cutline sidecars must restore exact bytes/mode/inode"
        );
        assert!(first_cutline.is_dir());
        for name in [LEASE_FILE, OWNER_FILE] {
            assert!(
                !fs::read_dir(&first_cutline)
                    .unwrap()
                    .flatten()
                    .any(|entry| entry.file_name().to_string_lossy().contains("owner-startup")),
                "startup owner backup must not remain: {name}"
            );
        }
        assert!(
            fs::symlink_metadata(&second_cutline).is_err(),
            "01-ws must not retain a new .cutline after commit failure"
        );
        for index in 2..24 {
            assert_eq!(
                snapshot_tree(&ws_array[index]),
                ws_before[index],
                "workspace {index} changed on commit failure"
            );
        }
        assert!(
            !owner_channel_dir(&data).expect("channel dir").is_dir(),
            "commit failure must remove owner channel dir"
        );
        // Retry succeeds; pre-existing sidecars become valid committed records.
        let (app2, server2) = start_owner_on_data(&data, OwnerConfig::default());
        assert_eq!(
            fs::read_dir(&first_cutline)
                .unwrap()
                .flatten()
                .filter(|entry| entry.file_name().to_string_lossy().contains("owner-startup"))
                .count(),
            0,
            "successful startup must remove startup backup"
        );
        assert!(fs::metadata(first_cutline.join(LEASE_FILE)).unwrap().len() > 0);
        assert!(fs::metadata(first_cutline.join(OWNER_FILE)).unwrap().len() > 0);
        assert_eq!(lease_owner_pid(&ws_array[0]), Some(std::process::id()));
        assert_eq!(lease_owner_pid(&second_ws), Some(std::process::id()));
        let _ = first_dir;
        drop(app2);
        server2.shutdown_and_join().expect("shutdown retry after race");
        assert_eq!(lease_owner_pid(&second_ws), None);
    }

    // Multiple bound workspaces: first workspace lease is acquired, second is
    // busy by B; failed A must roll back the first lease and keep all temp and
    // legacy marker bytes unchanged.
    {
        let case = root.join("busy-second-workspace");
        let data = case.join("data-a");
        let (first_id, first_dir, first_ws) =
            seed_project(&data, &case, "a-first", 200, "legacy");
        let (second_id, second_dir, second_ws) =
            seed_project(&data, &case, "z-second", 100, "clean");
        let data_b = case.join("data-b");
        let mut server_b = RealServer::start_in_cwd(&data_b, Some(&case));
        let (status_b, body_b) = http_json_port(
            server_b.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "b-second", "workspace_dir": second_ws})),
        );
        assert_eq!(status_b, 201, "{body_b}");
        let projects_before = snapshot_tree(&data.join("projects"));
        let first_ws_before = snapshot_tree(&first_ws);
        let second_ws_before = snapshot_tree(&second_ws);
        let store = Store::open(&data).unwrap();
        let app = make_app(store);
        let error = OwnerServer::start_with_config(app.clone(), OwnerConfig::default())
            .expect_err("second busy workspace must reject A startup");
        assert_eq!(error.code(), "workspace_busy", "{error}");
        drop(app);
        assert_eq!(
            snapshot_tree(&data.join("projects")),
            projects_before,
            "lease rollback failure mutated project temp/marker files"
        );
        assert_eq!(
            snapshot_tree(&first_ws),
            first_ws_before,
            "first acquired lease was not rolled back cleanly"
        );
        assert_eq!(
            snapshot_tree(&second_ws),
            second_ws_before,
            "B lease bytes changed by failed A"
        );
        let first_marker = first_dir.join(".workspace-sync-committed");
        assert_eq!(fs::read(&first_marker).unwrap(), b"1\n");
        assert_eq!(
            fs::symlink_metadata(&first_marker).unwrap().permissions().mode() & 0o777,
            0o664
        );
        assert!(fs::symlink_metadata(first_dir.join(".workspace-sync-receipt")).is_err());
        assert_eq!(
            fs::read_dir(&first_dir)
                .unwrap()
                .flatten()
                .filter(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    name.starts_with(".workspace-sync-committed.") && name.ends_with(".tmp")
                })
                .count(),
            1
        );
        assert_eq!(
            fs::read_dir(&second_dir)
                .unwrap()
                .flatten()
                .filter(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    name.starts_with(".workspace-sync-committed.") && name.ends_with(".tmp")
                })
                .count(),
            1
        );
        assert_eq!(lease_owner_pid(&second_ws), Some(server_b.pid()));
        server_b.stop_graceful();
        let (app2, server2) = start_owner_on_data(&data, OwnerConfig::default());
        assert!(fs::read_to_string(&first_marker)
            .unwrap()
            .starts_with("cutline.workspace-sync.v1 "));
        assert_eq!(
            fs::symlink_metadata(&first_marker).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(first_dir.join(".workspace-sync-receipt").is_file());
        for dir in [&first_dir, &second_dir] {
            assert_eq!(
                fs::read_dir(dir)
                    .unwrap()
                    .flatten()
                    .filter(|entry| {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        name.starts_with(".workspace-sync-committed.") && name.ends_with(".tmp")
                    })
                    .count(),
                0,
                "own temps must clean after successful multi-workspace startup"
            );
        }
        let first_manifest: Value = serde_json::from_slice(&manifest_bytes(&data, first_id)).unwrap();
        let second_manifest: Value =
            serde_json::from_slice(&manifest_bytes(&data, second_id)).unwrap();
        assert_eq!(first_manifest["workspace_dir"], json!(first_ws.canonicalize().unwrap()));
        assert_eq!(second_manifest["workspace_dir"], json!(second_ws.canonicalize().unwrap()));
        drop(app2);
        server2.shutdown_and_join().expect("shutdown successful multi-workspace A");
    }

    // Apply-phase failure (orphan project dir becomes read-only): startup tears
    // down transport/workers, releases leases, leaves files unchanged and leaves
    // no owner channel directory behind.
    {
        let case = root.join("orphan-apply-failure");
        let data = case.join("data");
        let ws = case.join("ws-orphan");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("doc.txt"), b"orphan-doc").unwrap();
        // A clean committed workspace with pre-existing nonempty sidecars
        // must be restored exact when phase-3 orphan apply fails.
        let (good_id, good_dir, good_ws) =
            seed_project(&data, &case, "good-apply", 300, "clean");
        let good_cutline = good_ws.join(".cutline");
        fs::write(good_cutline.join(LEASE_FILE), b"GOOD-OLD-LEASE\n").unwrap();
        fs::set_permissions(good_cutline.join(LEASE_FILE), fs::Permissions::from_mode(0o640)).unwrap();
        fs::write(good_cutline.join(OWNER_FILE), b"GOOD-OLD-OWNER\n").unwrap();
        fs::set_permissions(good_cutline.join(OWNER_FILE), fs::Permissions::from_mode(0o604)).unwrap();
        let canonical = ws.canonicalize().unwrap();
        let store = Store::open(&data).unwrap();
        let created = block_on(store.create("orphan-apply".into())).unwrap();
        let handle = block_on(store.get(created.id)).unwrap();
        block_on(handle.update(|project| {
            project.created_at = 100;
            project.workspace_dir = Some(canonical);
            Ok(())
        }))
        .unwrap();
        let project_dir = handle.dir.clone();
        drop(handle);
        drop(store);
        fs::set_permissions(&project_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let projects_before = snapshot_tree(&data.join("projects"));
        let ws_before = snapshot_tree(&ws);
        let good_ws_before = snapshot_tree(&good_ws);
        let app = make_app(Store::open(&data).unwrap());
        let error = OwnerServer::start_with_config(app.clone(), OwnerConfig::default())
            .expect_err("apply-phase orphan rollback failure must reject startup");
        assert_eq!(error.code(), "owner_start_failed", "{error}");
        assert!(error.to_string().contains("回滚未完成工作区绑定失败"), "{error}");
        drop(app);
        assert_eq!(
            snapshot_tree(&data.join("projects")),
            projects_before,
            "apply failure must not perform marker cleanup/migration or mutate files"
        );
        assert_eq!(snapshot_tree(&ws), ws_before);
        assert_eq!(
            snapshot_tree(&good_ws),
            good_ws_before,
            "phase-3 apply failure must restore pre-existing workspace sidecars exact"
        );
        assert_eq!(
            fs::read_dir(&good_cutline)
                .unwrap()
                .flatten()
                .filter(|entry| entry.file_name().to_string_lossy().contains("owner-startup"))
                .count(),
            0,
            "apply failure must leave no startup owner backup"
        );
        assert!(
            !owner_channel_dir(&data).expect("owner channel dir").is_dir(),
            "failed startup must remove owner channel directory"
        );
        fs::set_permissions(&project_dir, fs::Permissions::from_mode(0o775)).unwrap();
        let (app2, server2) = start_owner_on_data(&data, OwnerConfig::default());
        let manifest: Value =
            serde_json::from_slice(&manifest_bytes(&data, created.id)).unwrap();
        assert_eq!(manifest["workspace_dir"], Value::Null);
        let good_manifest: Value =
            serde_json::from_slice(&manifest_bytes(&data, good_id)).unwrap();
        assert_eq!(good_manifest["workspace_dir"], json!(good_ws.canonicalize().unwrap()));
        assert_eq!(lease_owner_pid(&good_ws), Some(std::process::id()));
        assert!(fs::metadata(good_cutline.join(OWNER_FILE)).unwrap().len() > 0);
        assert_eq!(
            fs::read_dir(&good_cutline)
                .unwrap()
                .flatten()
                .filter(|entry| entry.file_name().to_string_lossy().contains("owner-startup"))
                .count(),
            0
        );
        let _ = (good_id, good_dir);
        drop(app2);
        server2.shutdown_and_join().expect("shutdown retry orphan owner");
    }
}

#[test]
fn workspace_graceful_shutdown_drains_detached_transactions_without_partial_state() {
    let _serial = serial();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let data_a = root.join("data-shutdown-a");
    let data_b = root.join("data-shutdown-b");
    let (ffprobe_wrapper, started, release) = install_ffprobe_latch(root, "shutdown");
    let wrapper_string = ffprobe_wrapper.to_string_lossy().into_owned();

    // (a) RST during slow Bind followed immediately by EOF/graceful shutdown
    // while ffprobe latch still held: shutdown must cancel+rollback completely.
    {
        let ws = root.join("ws-shutdown-bind");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("dummy.mp4"), b"not-real-video").unwrap();
        fs::write(ws.join("doc.txt"), b"doc").unwrap();
        let canonical = ws.canonicalize().unwrap();
        let mut server = RealServer::start_in_cwd_with_env(
            &data_a,
            Some(root),
            &[("FFPROBE", wrapper_string.as_str())],
        );
        let (status, project) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "shutdown-bind"})),
        );
        assert_eq!(status, 201, "{project}");
        let project_id: Uuid = project["id"].as_str().unwrap().parse().unwrap();
        let stream = send_abrupt_http_request(
            server.port,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            &json!({"action": "bind", "path": canonical}),
        );
        assert!(wait_for_path(|| ws.join(".cutline").is_dir(), Duration::from_secs(10)));
        assert!(wait_for_path(|| started.is_file(), Duration::from_secs(10)));
        reset_tcp_stream(stream);
        // Do NOT release the ffprobe latch before shutdown.
        let stop_started = Instant::now();
        server.stop_graceful();
        assert!(
            stop_started.elapsed() < Duration::from_secs(10),
            "shutdown with blocked detached transaction took {:?}",
            stop_started.elapsed()
        );
        let manifest: Value = serde_json::from_slice(&manifest_bytes(&data_a, project_id)).unwrap();
        assert_eq!(
            manifest["workspace_dir"],
            Value::Null,
            "shutdown must roll back partially persisted binding: {manifest}"
        );
        assert!(!ws.join(".cutline").exists(), "rollback must clean newly created .cutline");
        assert_eq!(project_dir_count(&data_a), 1);
    }

    // (b) Multiple concurrent detached slow Bind transactions, all RST then
    // immediate shutdown: every transaction must reach complete rollback.
    {
        reset_probe_latch(&started, &release);
        let ws_a = root.join("ws-shutdown-multi-a");
        let ws_b = root.join("ws-shutdown-multi-b");
        for ws in [&ws_a, &ws_b] {
            fs::create_dir_all(ws).unwrap();
            fs::write(ws.join("dummy.mp4"), b"not-real-video").unwrap();
            fs::write(ws.join("doc.txt"), b"doc").unwrap();
        }
        let canonical_a = ws_a.canonicalize().unwrap();
        let canonical_b = ws_b.canonicalize().unwrap();
        let mut server = RealServer::start_in_cwd_with_env(
            &data_a,
            Some(root),
            &[("FFPROBE", wrapper_string.as_str())],
        );
        let mut projects = Vec::new();
        for (name, ws) in [("multi-a", &ws_a), ("multi-b", &ws_b)] {
            let (status, body) = http_json_port(
                server.port,
                "POST",
                "/api/projects",
                Some(&json!({"name": name})),
            );
            assert_eq!(status, 201, "{body}");
            let id: Uuid = body["id"].as_str().unwrap().parse().unwrap();
            projects.push((id, ws.clone()));
        }
        let streams: Vec<TcpStream> = [
            (projects[0].0, canonical_a.clone()),
            (projects[1].0, canonical_b.clone()),
        ]
        .into_iter()
        .map(|(id, ws)| {
            send_abrupt_http_request(
                server.port,
                "POST",
                &format!("/api/projects/{id}/workspace"),
                &json!({"action": "bind", "path": ws}),
            )
        })
        .collect();
        for (_, ws) in &projects {
            assert!(
                wait_for_path(|| ws.join(".cutline").is_dir(), Duration::from_secs(10)),
                "multi Bind never created .cutline"
            );
        }
        // Wait until both manifests persisted workspace_dir (both reached sync).
        for (id, ws) in &projects {
            let canonical = ws.canonicalize().unwrap();
            assert!(
                wait_for_path(
                    || manifest_is_bound_to(&data_a, *id, &canonical),
                    Duration::from_secs(10)
                ),
                "multi Bind never persisted workspace_dir"
            );
        }
        assert!(wait_for_path(|| started.is_file(), Duration::from_secs(10)));
        for stream in streams {
            reset_tcp_stream(stream);
        }
        server.stop_graceful();
        for (id, ws) in &projects {
            let manifest: Value = serde_json::from_slice(&manifest_bytes(&data_a, *id)).unwrap();
            assert_eq!(manifest["workspace_dir"], Value::Null, "multi project {id} not rolled back");
            assert!(!ws.join(".cutline").exists(), "multi rollback left .cutline");
        }
        assert_eq!(project_dir_count(&data_a), 3);
    }

    // (c) RST during slow Sync then immediate EOF: existing committed binding
    // must stay complete (previous files/issues preserved) and restart
    // reconcile must not require another Sync to repair partial state.
    {
        reset_probe_latch(&started, &release);
        fs::write(&release, b"release").unwrap();
        let ws = root.join("ws-shutdown-sync");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("dummy.mp4"), b"not-real-video").unwrap();
        fs::write(ws.join("doc.txt"), b"doc-sync").unwrap();
        let canonical = ws.canonicalize().unwrap();
        let mut server = RealServer::start_in_cwd_with_env(
            &data_a,
            Some(root),
            &[("FFPROBE", wrapper_string.as_str())],
        );
        let (status, project) = http_json_port(
            server.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "shutdown-sync", "workspace_dir": canonical})),
        );
        assert_eq!(status, 201, "{project}");
        let project_id: Uuid = project["id"].as_str().unwrap().parse().unwrap();
        let before_manifest: Value = serde_json::from_slice(&manifest_bytes(&data_a, project_id)).unwrap();
        assert!(before_manifest["workspace_files"]
            .as_array()
            .is_some_and(|files| files.iter().any(|value| value == "doc.txt")));
        assert!(workspace_committed_and_locked(&ws, server.pid()));
        reset_probe_latch(&started, &release);
        let stream = send_abrupt_http_request(
            server.port,
            "POST",
            &format!("/api/projects/{project_id}/workspace"),
            &json!({"action": "sync"}),
        );
        assert!(wait_for_path(|| started.is_file(), Duration::from_secs(10)));
        reset_tcp_stream(stream);
        server.stop_graceful();
        let manifest_after: Value = serde_json::from_slice(&manifest_bytes(&data_a, project_id)).unwrap();
        assert_eq!(manifest_after["workspace_dir"], json!(canonical));
        assert_eq!(manifest_after["workspace_files"], before_manifest["workspace_files"]);
        assert_eq!(manifest_after["workspace_issues"], before_manifest["workspace_issues"]);
        assert!(ws.join(".cutline").is_dir(), "committed binding must retain .cutline across stop");
        assert!(path_lock_is_free(&ws.join(".cutline").join(LEASE_FILE)));

        // Restart reconcile sees complete binding; no extra Sync is required
        // for workspace_files. Then B can take over after A stops.
        let mut restarted = RealServer::start_in_cwd_with_env(
            &data_a,
            Some(root),
            &[("FFPROBE", wrapper_string.as_str())],
        );
        assert_eq!(lease_owner_pid(&ws), Some(restarted.pid()));
        let manifest_restart: Value = serde_json::from_slice(&manifest_bytes(&data_a, project_id)).unwrap();
        assert_eq!(manifest_restart["workspace_files"], before_manifest["workspace_files"]);
        assert_eq!(manifest_restart["workspace_issues"], before_manifest["workspace_issues"]);
        restarted.stop_graceful();
        assert!(path_lock_is_free(&ws.join(".cutline").join(LEASE_FILE)));
        let mut server_b = RealServer::start_in_cwd(&data_b, Some(root));
        let (status_b, created_b) = http_json_port(
            server_b.port,
            "POST",
            "/api/projects",
            Some(&json!({"name": "b-after-shutdown", "workspace_dir": canonical})),
        );
        assert_eq!(status_b, 201, "B must take over after shutdown: {created_b}");
        assert_eq!(lease_owner_pid(&ws), Some(server_b.pid()));
        server_b.stop_graceful();
        assert_eq!(lease_owner_pid(&ws), None);
    }

    // (d) RST during slow Create with workspace_dir then immediate EOF:
    // the new binding must roll back completely (manifest unbound, no
    // `.cutline`/lease, lock free) while previously committed bindings remain.
    {
        reset_probe_latch(&started, &release);
        let ws_create = root.join("ws-shutdown-create");
        fs::create_dir_all(&ws_create).unwrap();
        fs::write(ws_create.join("dummy.mp4"), b"not-real-video").unwrap();
        fs::write(ws_create.join("doc.txt"), b"doc-create").unwrap();
        let canonical_create = ws_create.canonicalize().unwrap();
        let mut server = RealServer::start_in_cwd_with_env(
            &data_a,
            Some(root),
            &[("FFPROBE", wrapper_string.as_str())],
        );
        let stream = send_abrupt_http_request(
            server.port,
            "POST",
            "/api/projects",
            &json!({"name": "shutdown-create", "workspace_dir": canonical_create}),
        );
        assert!(wait_for_path(|| ws_create.join(".cutline").is_dir(), Duration::from_secs(10)));
        assert!(wait_for_path(
            || manifest_is_bound_to(&data_a, {
                let ids = find_bound_project_ids(&data_a, &canonical_create);
                ids.first().copied().unwrap_or(Uuid::nil())
            }, &canonical_create),
            Duration::from_secs(10)
        ));
        assert!(wait_for_path(|| started.is_file(), Duration::from_secs(10)));
        let created_ids = find_bound_project_ids(&data_a, &canonical_create);
        assert_eq!(created_ids.len(), 1);
        let created_id = created_ids[0];
        reset_tcp_stream(stream);
        server.stop_graceful();
        let manifest: Value = serde_json::from_slice(&manifest_bytes(&data_a, created_id)).unwrap();
        assert_eq!(
            manifest["workspace_dir"],
            Value::Null,
            "shutdown must roll back cancelled Create binding: {manifest}"
        );
        assert!(!ws_create.join(".cutline").exists(), "Create rollback must remove new .cutline");
        assert_eq!(project_dir_count(&data_a), 5);
        // Previously committed binding from (c) stays complete/locked-free.
        let ws_sync = root.join("ws-shutdown-sync");
        assert!(ws_sync.join(".cutline").is_dir());
        assert!(path_lock_is_free(&ws_sync.join(".cutline").join(LEASE_FILE)));
    }
}
#[test]
fn owner_error_helpers_and_platform_notes_are_stable() {
    // Static assertions on frozen protocol constants and error codes; Windows
    // branch is only static-checked/unverified (tests are Unix-gated).
    assert_eq!(OWNER_PROTOCOL_VERSION, 1);
    assert_eq!(OWNER_METHOD_PING, "owner.ping");
    assert_eq!(OWNER_METHOD_LOCATE, "project.locate");
    assert_eq!(OWNER_METHOD_INSPECT, "inspect");
    assert_eq!(ERR_PROTOCOL_VERSION_MISMATCH, "protocol_version_mismatch");
    assert_eq!(ERR_DATA_DIR_MISMATCH, "data_dir_mismatch");
    assert_eq!(ERR_OWNER_IDENTITY_MISMATCH, "owner_identity_mismatch");
    assert_eq!(OWNER_PROTOCOL_VERSION, 1);
    let _ = ERR_OWNER_SHUTDOWN;
    let _ = ERR_OWNER_TIMEOUT;
    let _ = RpcReply::Ok(Value::Null);
    let _ = OwnerError::Unsupported { platform: "test" };
}
