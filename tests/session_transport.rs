//! T07-B local transport tests (Unix domain sockets; run on macOS/Linux).
//!
//! The server and concurrent client helpers run as independent child
//! processes. Raw `UnixStream` connections from the parent process exercise
//! framing limits, half-closes and abrupt disconnects across process
//! boundaries. Windows named-pipe coverage is Unix-gated here and not run on
//! Windows; see `src/session/transport.rs` for the unverified Windows adapter.

#![cfg(unix)]

use std::{
    io::{Read, Write},
    net::Shutdown,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use cutline::session::transport::{
    DEFAULT_MAX_REQUEST_BYTES, LocalTransport, RpcError, RpcReply, RpcRequest, SOCKET_FILE,
    TransportClient, TransportConfig, TransportError, TransportShutdown, RequestId,
};
use serde_json::{Value, json};
use uuid::Uuid;

const HELPER_ENV: &str = "CUTLINE_TRANSPORT_HELPER";
const ARGS_ENV: &str = "CUTLINE_TRANSPORT_ARGS";
const HELPER_TEST: &str = "subprocess_helper";

// ---------------------------------------------------------------------------
// Markers / child helpers
// ---------------------------------------------------------------------------

fn write_marker(path: &Path, bytes: &[u8]) {
    let temporary = path.with_file_name(format!(".marker-{}", Uuid::new_v4().simple()));
    std::fs::write(&temporary, bytes).expect("write marker temp");
    std::fs::rename(&temporary, path).expect("publish marker");
}

fn write_json_marker(path: &Path, value: &Value) {
    write_marker(
        path,
        serde_json::to_string(value).expect("serialize marker").as_bytes(),
    );
}

fn wait_for_file(path: &Path, timeout: Duration) -> bool {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if path.is_file() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

fn wait_for_json(path: &Path, timeout: Duration) -> Value {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if let Ok(bytes) = std::fs::read(path)
            && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
        {
            return value;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for JSON marker {}", path.display());
}

fn spawn_helper(mode: &str, args: &Value) -> Child {
    Command::new(std::env::current_exe().expect("current test executable"))
        .args(["--exact", HELPER_TEST, "--ignored", "--nocapture"])
        .env(HELPER_ENV, mode)
        .env(ARGS_ENV, serde_json::to_string(args).expect("helper args"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn helper process")
}

fn wait_child_with_timeout(
    child: &mut Child,
    timeout: Duration,
) -> Option<std::process::ExitStatus> {
    let started = Instant::now();
    loop {
        match child.try_wait().expect("poll child") {
            Some(status) => return Some(status),
            None if started.elapsed() >= timeout => return None,
            None => thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn finish_child(mut child: Child, label: &str) -> std::process::ExitStatus {
    let Some(status) = wait_child_with_timeout(&mut child, Duration::from_secs(20)) else {
        let _ = child.kill();
        let output = child.wait_with_output().expect("wait timed-out child");
        panic!(
            "helper {label} did not exit in time\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    assert!(
        status.success(),
        "helper {label} failed with {status}\nstderr:\n{stderr}"
    );
    status
}

fn kill_child(mut child: Child, label: &str) -> std::process::ExitStatus {
    assert!(
        child.try_wait().expect("poll helper before kill").is_none(),
        "helper {label} exited before it was killed"
    );
    child.kill().expect("kill helper");
    child.wait().expect("reap killed helper")
}

fn private_run_dir(path: &Path) {
    std::fs::create_dir_all(path).expect("create run dir");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .expect("chmod run dir 0700");
}

fn helper_handler(request: &RpcRequest) -> Result<Value, RpcError> {
    match request.method.as_str() {
        "inspect" => {
            // Hold the request briefly so concurrent clients really overlap.
            thread::sleep(Duration::from_millis(30));
            Ok(json!({
                "pid": std::process::id(),
                "params": request.params,
            }))
        }
        "echo" => Ok(request.params.clone()),
        "fail" => Err(RpcError::new("handler_failed", "模拟处理器失败")),
        "panic" => panic!("模拟传输处理器崩溃"),
        "long_error" => Err(RpcError::new("long_message", "中".repeat(200))),
        "big" => Ok(Value::String("x".repeat(8192))),
        other => Err(RpcError::new(
            "unknown_method",
            format!("未知方法 {other}"),
        )),
    }
}

// ---------------------------------------------------------------------------
// Ignored child-process entry point
// ---------------------------------------------------------------------------

#[test]
#[ignore]
fn subprocess_helper() {
    let Ok(mode) = std::env::var(HELPER_ENV) else {
        return;
    };
    let args: Value = serde_json::from_str(
        &std::env::var(ARGS_ENV).expect("helper args environment variable"),
    )
    .expect("helper args JSON");
    match mode.as_str() {
        "serve" => helper_serve(&args),
        "client_call" => helper_client_call(&args),
        other => panic!("unknown transport helper mode {other}"),
    }
}

fn helper_serve(args: &Value) {
    let dir = PathBuf::from(args["dir"].as_str().expect("dir"));
    let ready = PathBuf::from(args["ready"].as_str().expect("ready"));
    let release = PathBuf::from(args["release"].as_str().expect("release"));
    let mut config = TransportConfig::default();
    if let Some(value) = args.get("max_request_bytes").and_then(Value::as_u64) {
        config.max_request_bytes = value as usize;
    }
    if let Some(value) = args.get("max_response_bytes").and_then(Value::as_u64) {
        config.max_response_bytes = value as usize;
    }
    let server = LocalTransport::bind_with_config(&dir, config).expect("helper bind");
    let endpoint = server.endpoint().to_path_buf();
    let shutdown = server.shutdown_handle();
    write_json_marker(
        &ready,
        &json!({
            "pid": std::process::id(),
            "endpoint": endpoint,
        }),
    );
    let watcher_shutdown = shutdown.clone();
    let watcher = thread::spawn(move || {
        // Also stop if the parent fails before writing the release marker.
        wait_for_file(&release, Duration::from_secs(60));
        watcher_shutdown.shutdown();
    });
    server
        .serve_until(helper_handler, shutdown)
        .expect("helper serve");
    let _ = watcher.join();
}

fn helper_client_call(args: &Value) {
    let dir = PathBuf::from(args["dir"].as_str().expect("dir"));
    let method = args["method"].as_str().expect("method");
    let params = args.get("params").cloned().unwrap_or(Value::Null);
    let result = PathBuf::from(args["result"].as_str().expect("result"));
    let timeout_ms = args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(5000);
    let payload = match TransportClient::connect_with_timeout(&dir, Duration::from_millis(timeout_ms)) {
        Ok(mut client) => match client.request(method, params) {
            Ok(response) => {
                let id = serde_json::to_value(&response.id).expect("serialize id");
                match response.reply {
                    RpcReply::Ok(value) => json!({
                        "status": "ok",
                        "id": id,
                        "result": value,
                    }),
                    RpcReply::Error(error) => json!({
                        "status": "rpc_error",
                        "id": id,
                        "code": error.code,
                        "message": error.message,
                    }),
                }
            }
            Err(error) => json!({
                "status": "transport_error",
                "code": error.code(),
                "message": error.to_string(),
            }),
        },
        Err(error) => json!({
            "status": "connect_error",
            "code": error.code(),
            "message": error.to_string(),
        }),
    };
    write_json_marker(&result, &payload);
}

// ---------------------------------------------------------------------------
// Test utilities
// ---------------------------------------------------------------------------

fn connect_raw(directory: &Path) -> UnixStream {
    let stream = UnixStream::connect(directory.join(SOCKET_FILE)).expect("raw connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("raw read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .expect("raw write timeout");
    stream
}

fn read_raw_line(stream: &mut UnixStream) -> Value {
    let mut buffer = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => panic!(
                "unexpected EOF before newline; buffered: {}",
                String::from_utf8_lossy(&buffer)
            ),
            Ok(_) => {
                if byte[0] == b'\n' {
                    if buffer.last() == Some(&b'\r') {
                        buffer.pop();
                    }
                    return serde_json::from_slice(&buffer).expect("response line is JSON");
                }
                buffer.push(byte[0]);
            }
            Err(error) => panic!(
                "raw read failed: {error}; buffered: {}",
                String::from_utf8_lossy(&buffer)
            ),
        }
    }
}

fn read_raw_line_or_eof(stream: &mut UnixStream) -> Option<Value> {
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
                    return Some(serde_json::from_slice(&buffer).expect("response line is JSON"));
                }
                buffer.push(byte[0]);
            }
            Err(error) => panic!("raw read failed: {error}"),
        }
    }
}

fn error_code(value: &Value) -> &str {
    value["error"]["code"].as_str().unwrap_or("<missing>")
}

fn start_child_server(
    temp: &Path,
    name: &str,
    max_request_bytes: usize,
    max_response_bytes: usize,
) -> (PathBuf, PathBuf, PathBuf, Child, u32, PathBuf) {
    let run_dir = temp.join(name);
    private_run_dir(&run_dir);
    let ready = temp.join(format!("{name}-ready.json"));
    let release = temp.join(format!("{name}-release"));
    let child = spawn_helper(
        "serve",
        &json!({
            "dir": run_dir,
            "ready": ready,
            "release": release,
            "max_request_bytes": max_request_bytes,
            "max_response_bytes": max_response_bytes,
        }),
    );
    assert!(
        wait_for_file(&ready, Duration::from_secs(20)),
        "server helper {name} did not become ready"
    );
    let info = wait_for_json(&ready, Duration::from_secs(2));
    let pid = u32::try_from(info["pid"].as_u64().expect("server pid")).expect("pid fits u32");
    let endpoint = PathBuf::from(info["endpoint"].as_str().expect("endpoint"));
    (run_dir, ready, release, child, pid, endpoint)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn unix_transport_serves_concurrent_processes_and_survives_client_faults() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (run_dir, _ready, release, server_child, server_pid, endpoint) =
        start_child_server(temp.path(), "run", 512, 2048);

    // Endpoint lives in the private directory with owner-only permissions.
    assert_eq!(endpoint, run_dir.join(SOCKET_FILE));
    let socket_meta = std::fs::symlink_metadata(&endpoint).expect("socket metadata");
    assert!(socket_meta.file_type().is_socket());
    assert_eq!(socket_meta.permissions().mode() & 0o777, 0o600);
    let dir_meta = std::fs::symlink_metadata(&run_dir).expect("run dir metadata");
    assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);

    // Multiple independent client processes call the child server concurrently.
    let mut client_children = Vec::new();
    let mut client_results = Vec::new();
    for index in 0..4 {
        let result = temp.path().join(format!("client-{index}.json"));
        let child = spawn_helper(
            "client_call",
            &json!({
                "dir": run_dir,
                "method": "inspect",
                "params": {"client": index},
                "result": result,
            }),
        );
        client_children.push(child);
        client_results.push(result);
    }
    let client_pids: Vec<u32> = client_children.iter().map(Child::id).collect();
    for (index, child) in client_children.into_iter().enumerate() {
        finish_child(child, &format!("client-{index}"));
    }
    for (index, result) in client_results.iter().enumerate() {
        let value = wait_for_json(result, Duration::from_secs(5));
        assert_eq!(value["status"], "ok", "client {index}: {value}");
        assert_eq!(value["result"]["pid"].as_u64(), Some(u64::from(server_pid)));
        assert_eq!(value["result"]["params"]["client"], json!(index));
    }

    // Parent-process client: ping builtin, handler dispatch, explicit string id,
    // structured remote errors and local validation failures.
    let mut client = TransportClient::connect(&run_dir).expect("connect parent client");
    assert_eq!(client.ping().expect("ping"), json!({"pong": true}));
    let echo = client
        .call("echo", json!({"a": [1, 2], "b": "中文"}))
        .expect("echo call");
    assert_eq!(echo, json!({"a": [1, 2], "b": "中文"}));
    let explicit = client
        .request_with_id(RequestId::String("abc".into()), "echo", json!(7))
        .expect("explicit id");
    assert_eq!(explicit.id, Some(RequestId::String("abc".into())));
    assert_eq!(explicit.result(), Some(&json!(7)));
    let unknown = client
        .request("no_such_method", Value::Null)
        .expect("unknown method is an application error response");
    assert_eq!(unknown.error().map(|error| error.code.as_str()), Some("unknown_method"));
    assert!(unknown.id.is_some(), "error response echoes request id");
    let remote_error = client.call("fail", Value::Null).expect_err("handler failure");
    assert!(matches!(remote_error, TransportError::Rpc { .. }));
    assert_eq!(remote_error.code(), "rpc_error");

    // A panicking handler is caught, returns a structured response on the same
    // connection, and the server keeps serving.
    let panicked = client
        .request("panic", Value::Null)
        .expect("handler panic becomes a structured response");
    assert!(panicked.id.is_some());
    assert_eq!(
        panicked.error().map(|error| error.code.as_str()),
        Some("handler_error")
    );
    assert_eq!(
        client.ping().expect("server alive after handler panic"),
        json!({"pong": true})
    );

    // Long CJK error messages are byte-truncated on a char boundary instead of
    // being downgraded to handler_error.
    let long_error = client
        .request("long_error", Value::Null)
        .expect("long error response");
    let long_payload = long_error.error().expect("structured long error");
    assert_eq!(long_payload.code, "long_message");
    assert_eq!(long_payload.message.len(), 510);
    assert!(long_payload.message.chars().all(|character| character == '中'));
    assert_eq!(
        client.ping().expect("server alive after long CJK error"),
        json!({"pong": true})
    );
    assert!(matches!(
        client.request("bad method", Value::Null),
        Err(TransportError::InvalidRequest(_))
    ));
    assert!(matches!(
        client.request_with_id(RequestId::String(" padded".into()), "ping", Value::Null),
        Err(TransportError::InvalidRequest(_))
    ));
    drop(client);

    // Fragmented request followed by two complete lines in one write.
    {
        let mut stream = connect_raw(&run_dir);
        stream
            .write_all(br#"{"id":"frag","met"#)
            .expect("write first fragment");
        stream.flush().expect("flush fragment");
        thread::sleep(Duration::from_millis(30));
        stream
            .write_all(
                br#"hod":"echo","params":{"v":1}}
{"id":2,"method":"ping"}
{"id":3,"method":"ping"}"#,
            )
            .expect("write remaining lines");
        stream.flush().expect("flush remaining lines");
        stream.write_all(b"\n").expect("terminate final line");
        let first = read_raw_line(&mut stream);
        assert_eq!(first["id"], json!("frag"));
        assert_eq!(first["ok"], json!(true));
        assert_eq!(first["result"], json!({"v": 1}));
        let second = read_raw_line(&mut stream);
        assert_eq!(second["id"], json!(2));
        assert_eq!(second["result"], json!({"pong": true}));
        let third = read_raw_line(&mut stream);
        assert_eq!(third["id"], json!(3));
        assert_eq!(third["result"], json!({"pong": true}));
    }

    // Empty lines, invalid JSON, bad envelopes and CRLF keep the connection
    // usable for subsequent requests.
    {
        let mut stream = connect_raw(&run_dir);
        stream.write_all(b"\n").expect("write empty line");
        let empty = read_raw_line(&mut stream);
        assert_eq!(empty["id"], Value::Null);
        assert_eq!(empty["ok"], json!(false));
        assert_eq!(error_code(&empty), "empty_request");
        stream.write_all(b"not-json\n").expect("write bad json");
        let bad_json = read_raw_line(&mut stream);
        assert_eq!(bad_json["id"], Value::Null);
        assert_eq!(error_code(&bad_json), "invalid_json");
        stream
            .write_all(b"{\"id\":7}\n")
            .expect("write missing method");
        let missing = read_raw_line(&mut stream);
        assert_eq!(missing["id"], json!(7));
        assert_eq!(error_code(&missing), "invalid_request");
        stream
            .write_all(b"{\"id\":8,\"method\":\"ping\",\"extra\":1}\n")
            .expect("write unknown field");
        let extra = read_raw_line(&mut stream);
        assert_eq!(extra["id"], json!(8));
        assert_eq!(error_code(&extra), "invalid_request");
        stream
            .write_all(b"{\"id\":10,\"id\":11,\"method\":\"ping\"}\n")
            .expect("write duplicate top-level id");
        let duplicate = read_raw_line(&mut stream);
        assert_eq!(duplicate["id"], Value::Null);
        assert_eq!(duplicate["ok"], json!(false));
        assert_eq!(error_code(&duplicate), "invalid_request");
        assert!(
            duplicate["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("重复"))
        );
        stream
            .write_all(b"{\"id\":9,\"method\":\"ping\"}\r\n")
            .expect("write CRLF ping");
        let crlf = read_raw_line(&mut stream);
        assert_eq!(crlf["id"], json!(9));
        assert_eq!(crlf["result"], json!({"pong": true}));
        stream
            .write_all(b"{\"id\":12,\"method\":\"echo\",\"params\":{\"a\":1,\"a\":2}}\n")
            .expect("write nested duplicate keys");
        let nested = read_raw_line(&mut stream);
        assert_eq!(nested["id"], json!(12));
        assert_eq!(nested["result"], json!({"a": 2}));
    }

    // Oversized request line returns structured line_too_large and closes only
    // that connection; oversized response returns response_too_large and keeps
    // the connection alive.
    {
        let mut stream = connect_raw(&run_dir);
        stream
            .write_all(&vec![b'a'; 600])
            .expect("write oversized line without newline");
        let too_large = read_raw_line(&mut stream);
        assert_eq!(too_large["id"], Value::Null);
        assert_eq!(too_large["ok"], json!(false));
        assert_eq!(error_code(&too_large), "line_too_large");
        assert!(
            read_raw_line_or_eof(&mut stream).is_none(),
            "connection must close after oversized line"
        );
    }
    {
        let mut stream = connect_raw(&run_dir);
        stream
            .write_all(b"{\"id\":\"too-big\",\"method\":\"big\"}\n")
            .expect("write big request");
        let too_big = read_raw_line(&mut stream);
        assert_eq!(too_big["id"], json!("too-big"));
        assert_eq!(error_code(&too_big), "response_too_large");
        stream
            .write_all(b"{\"id\":\"after-big\",\"method\":\"ping\"}\n")
            .expect("write ping after big");
        let ping = read_raw_line(&mut stream);
        assert_eq!(ping["id"], json!("after-big"));
        assert_eq!(ping["result"], json!({"pong": true}));
    }

    // Half-close after a complete request still receives the response.
    {
        let mut stream = connect_raw(&run_dir);
        stream
            .write_all(b"{\"id\":\"half\",\"method\":\"inspect\",\"params\":{\"half\":true}}\n")
            .expect("write half-close request");
        stream.shutdown(Shutdown::Write).expect("half close write");
        let response = read_raw_line(&mut stream);
        assert_eq!(response["id"], json!("half"));
        assert_eq!(response["ok"], json!(true));
        assert_eq!(response["result"]["pid"].as_u64(), Some(u64::from(server_pid)));
        assert_eq!(response["result"]["params"]["half"], json!(true));
        assert!(
            read_raw_line_or_eof(&mut stream).is_none(),
            "server closes after processing EOF"
        );
    }

    // Keep a client open across the faults, without counting the preceding
    // raw protocol tests against the server's 350 ms idle deadline.
    let mut client = TransportClient::connect(&run_dir).expect("connect before faults");
    assert_eq!(client.ping().unwrap(), json!({"pong": true}));
    // Abrupt disconnects: partial request, connect/drop, request sent then
    // immediate full close. None may crash or poison the server.
    {
        let mut stream = connect_raw(&run_dir);
        stream.write_all(b"{\"id\":1,\"method\":\"insp").expect("write partial");
        drop(stream);
    }
    {
        let stream = connect_raw(&run_dir);
        drop(stream);
    }
    {
        let mut stream = connect_raw(&run_dir);
        stream
            .write_all(b"{\"id\":99,\"method\":\"inspect\",\"params\":{}}\n")
            .expect("write then close");
        let _ = stream.shutdown(Shutdown::Both);
        drop(stream);
    }
    // A successful round trip on a later connection confirms the server
    // accepted the queued connections before we check the existing client.
    let mut idle_client = TransportClient::connect(&run_dir).expect("idle client");
    assert_eq!(idle_client.ping().expect("idle ping"), json!({"pong": true}));
    assert_eq!(client.ping().expect("still alive after faults"), json!({"pong": true}));

    // Graceful shutdown while an existing client is connected and a second
    // client is already connected but idle.
    write_marker(&release, b"shutdown");
    let status = finish_child(server_child, "server graceful shutdown");
    assert!(status.success());
    assert!(
        !endpoint.exists(),
        "graceful shutdown removes its own socket file"
    );
    let existing_error = client
        .request("ping", Value::Null)
        .expect_err("existing client must observe server exit");
    assert_eq!(existing_error.code(), "disconnected", "{existing_error}");
    let idle_error = idle_client
        .request("ping", Value::Null)
        .expect_err("idle client must observe server exit");
    assert_eq!(idle_error.code(), "disconnected", "{idle_error}");
    let unavailable = TransportClient::connect_with_timeout(&run_dir, Duration::from_millis(500))
        .expect_err("connect after shutdown must fail");
    assert_eq!(unavailable.code(), "server_unavailable", "{unavailable}");

    // The same directory can be rebound immediately after graceful shutdown.
    let server = LocalTransport::bind(&run_dir).expect("rebind after graceful shutdown");
    let shutdown = server.shutdown_handle();
    let thread_shutdown = shutdown.clone();
    let server_thread = thread::spawn(move || server.serve_until(helper_handler, thread_shutdown));
    let mut rebound_client = TransportClient::connect(&run_dir).expect("connect rebound");
    assert_eq!(rebound_client.ping().expect("rebound ping"), json!({"pong": true}));
    drop(rebound_client);
    shutdown.shutdown();
    server_thread
        .join()
        .expect("join rebound server")
        .expect("rebound server result");
    assert!(!endpoint.exists());
    println!(
        "[transport-serve] server pid={server_pid} client pids={client_pids:?} concurrent inspect ok; fragments/multi-line/empty/invalid/CRLF/oversize/response_too_large/half-close/abrupt-disconnect survived; shutdown removed socket and rebind succeeded"
    );
}

#[test]
fn unix_transport_reclaims_stale_socket_after_crash_and_refuses_unsafe_endpoints() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (run_dir, _ready, _release, server_child, server_pid, endpoint) =
        start_child_server(temp.path(), "crash", 1024, 4096);
    {
        let mut client = TransportClient::connect(&run_dir).expect("connect crash server");
        assert_eq!(
            client.call("inspect", json!({})).expect("inspect")["pid"].as_u64(),
            Some(u64::from(server_pid))
        );
    }
    let old_identity = {
        let metadata = std::fs::symlink_metadata(&endpoint).expect("old socket metadata");
        (metadata.dev(), metadata.ino())
    };
    let status = kill_child(server_child, "crash server");
    assert!(!status.success());
    let stale_meta = std::fs::symlink_metadata(&endpoint).expect("stale socket remains");
    assert!(
        stale_meta.file_type().is_socket(),
        "SIGKILL leaves the socket node behind"
    );
    let unavailable = TransportClient::connect_with_timeout(&run_dir, Duration::from_millis(500))
        .expect_err("stale socket has no live server");
    assert_eq!(unavailable.code(), "server_unavailable", "{unavailable}");

    // Keep the old inode allocated while Linux unlinks and rebinds the name.
    // O_PATH holds the node without connecting to it or opening a listener.
    #[cfg(target_os = "linux")]
    let stale_node = rustix::fs::open(
        &endpoint,
        rustix::fs::OFlags::PATH | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .expect("pin stale socket");

    // Binding again safely identifies the stale socket and replaces it.
    let server = LocalTransport::bind(&run_dir).expect("reclaim stale socket");
    let shutdown = server.shutdown_handle();
    let thread_shutdown = shutdown.clone();
    let server_thread = thread::spawn(move || server.serve_until(helper_handler, thread_shutdown));
    let new_meta = std::fs::symlink_metadata(&endpoint).expect("new socket metadata");
    assert!(new_meta.file_type().is_socket());
    assert_ne!(
        (new_meta.dev(), new_meta.ino()),
        old_identity,
        "stale socket should have been replaced by a new socket node"
    );
    #[cfg(target_os = "linux")]
    assert_eq!(rustix::fs::fstat(stale_node).unwrap().st_nlink, 0);
    assert_eq!(new_meta.permissions().mode() & 0o777, 0o600);
    let mut client = TransportClient::connect(&run_dir).expect("connect reclaimed server");
    assert_eq!(client.ping().expect("reclaimed ping"), json!({"pong": true}));
    drop(client);
    shutdown.shutdown();
    server_thread
        .join()
        .expect("join reclaimed server")
        .expect("reclaimed server result");
    assert!(!endpoint.exists());

    // A live server's endpoint is never removed or replaced.
    let active_dir = temp.path().join("active");
    private_run_dir(&active_dir);
    let active_server = LocalTransport::bind(&active_dir).expect("bind active server");
    let active_shutdown = active_server.shutdown_handle();
    let active_endpoint = active_server.endpoint().to_path_buf();
    let thread_active_shutdown = active_shutdown.clone();
    let active_thread =
        thread::spawn(move || active_server.serve_until(helper_handler, thread_active_shutdown));
    let busy = LocalTransport::bind(&active_dir).expect_err("active endpoint must be busy");
    assert!(busy.is_busy());
    assert_eq!(busy.code(), "endpoint_busy");
    let mut active_client = TransportClient::connect(&active_dir).expect("active still serves");
    assert_eq!(active_client.ping().expect("active ping"), json!({"pong": true}));
    drop(active_client);
    active_shutdown.shutdown();
    active_thread
        .join()
        .expect("join active server")
        .expect("active server result");
    assert!(!active_endpoint.exists());

    // Regular file occupying the endpoint path: refused, content untouched.
    let file_dir = temp.path().join("occupied-by-file");
    private_run_dir(&file_dir);
    std::fs::write(file_dir.join(SOCKET_FILE), b"sentinel-file").expect("write sentinel");
    let error = LocalTransport::bind(&file_dir).expect_err("regular file occupancy");
    assert_eq!(error.code(), "endpoint_unsafe");
    assert_eq!(
        std::fs::read(file_dir.join(SOCKET_FILE)).expect("sentinel intact"),
        b"sentinel-file"
    );

    // Symlink at the endpoint path pointing to a victim file: refused.
    let link_dir = temp.path().join("occupied-by-symlink");
    private_run_dir(&link_dir);
    let victim = temp.path().join("victim.txt");
    std::fs::write(&victim, b"victim-data").expect("victim file");
    std::os::unix::fs::symlink(&victim, link_dir.join(SOCKET_FILE)).expect("symlink endpoint");
    let error = LocalTransport::bind(&link_dir).expect_err("symlink occupancy");
    assert_eq!(error.code(), "endpoint_unsafe");
    assert!(
        std::fs::symlink_metadata(link_dir.join(SOCKET_FILE))
            .expect("symlink still there")
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read(&victim).expect("victim intact"), b"victim-data");

    // Directory occupying the endpoint path: refused, contents untouched.
    let dir_occupied = temp.path().join("occupied-by-dir");
    private_run_dir(&dir_occupied);
    std::fs::create_dir(dir_occupied.join(SOCKET_FILE)).expect("directory at endpoint");
    std::fs::write(dir_occupied.join(SOCKET_FILE).join("inside.txt"), b"inside")
        .expect("inside file");
    let error = LocalTransport::bind(&dir_occupied).expect_err("directory occupancy");
    assert_eq!(error.code(), "endpoint_unsafe");
    assert_eq!(
        std::fs::read(dir_occupied.join(SOCKET_FILE).join("inside.txt")).expect("inside intact"),
        b"inside"
    );

    // Non-private directory permissions are rejected on Unix.
    let open_dir = temp.path().join("open-dir");
    private_run_dir(&open_dir);
    std::fs::set_permissions(&open_dir, std::fs::Permissions::from_mode(0o755))
        .expect("loosen dir");
    let error = LocalTransport::bind(&open_dir).expect_err("open directory");
    assert_eq!(error.code(), "endpoint_unsafe");
    assert!(!open_dir.join(SOCKET_FILE).exists());

    // Missing directory is an I/O error, not silently created.
    let missing = temp.path().join("missing-dir");
    let error = LocalTransport::bind(&missing).expect_err("missing directory");
    assert_eq!(error.code(), "io_error");
    assert!(!missing.exists());
    println!(
        "[transport-crash] server pid={server_pid} SIGKILL left stale socket; new bind replaced inode and served ping; active bind busy; file/symlink/dir/open-dir/missing-dir refused without modifying existing entries"
    );
}

#[test]
fn shutting_down_an_old_listener_preserves_a_rebound_socket() {
    let temp = tempfile::tempdir().unwrap();
    let run_dir = temp.path().join("rebind");
    private_run_dir(&run_dir);
    let old = LocalTransport::bind(&run_dir).unwrap();
    let endpoint = old.endpoint().to_owned();
    std::fs::remove_file(&endpoint).unwrap();
    let replacement = UnixListener::bind(&endpoint).unwrap();

    let shutdown = old.shutdown_handle();
    shutdown.shutdown();
    old.serve_until(helper_handler, shutdown).unwrap();

    let _client = UnixStream::connect(&endpoint).expect("replacement still reachable");
    replacement.set_nonblocking(true).unwrap();
    replacement.accept().expect("replacement accepted connection");
}

#[test]
fn client_drains_the_final_reply_and_reports_disconnect_on_the_next_request() {
    let temp = tempfile::tempdir().unwrap();
    let listener = UnixListener::bind(temp.path().join(SOCKET_FILE)).unwrap();
    let mut client = TransportClient::connect(temp.path()).unwrap();
    let (mut peer, _) = listener.accept().unwrap();
    let server = thread::spawn(move || {
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        peer.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        let request = read_raw_line(&mut peer);
        let reply = json!({"id": request["id"], "ok": true, "result": "x".repeat(32768)});
        writeln!(peer, "{reply}").unwrap();
    });
    assert_eq!(client.call("echo", Value::Null).unwrap(), "x".repeat(32768));
    server.join().unwrap();
    assert!(matches!(client.ping(), Err(TransportError::Disconnected { .. })));
}

#[test]
fn client_write_deadline_bounds_a_peer_that_does_not_read() {
    let temp = tempfile::tempdir().unwrap();
    let listener = UnixListener::bind(temp.path().join(SOCKET_FILE)).unwrap();
    let mut client = TransportClient::connect(temp.path()).unwrap();
    let _peer = listener.accept().unwrap();
    client.set_timeout(Duration::from_millis(150)).unwrap();
    let data = Value::String("x".repeat(4 * 1024 * 1024));
    let started = Instant::now();
    let error = client.request("echo", data).expect_err("peer is not reading");
    assert!(matches!(error, TransportError::Timeout { operation: "write", .. }), "{error}");
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn client_classifies_protocol_disconnect_and_timeout_errors() {
    let temp = tempfile::tempdir().expect("tempdir");
    enum Behavior {
        Garbage,
        WrongId,
        CloseWithoutReply,
        Silent,
    }
    fn fake_server(dir: PathBuf, behavior: Behavior, ready: mpsc::Sender<()>) {
        private_run_dir(&dir);
        let listener = UnixListener::bind(dir.join(SOCKET_FILE)).expect("fake listener");
        ready.send(()).expect("signal ready");
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("fake read timeout");
        let mut request = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            match stream.read(&mut byte) {
                Ok(0) => break,
                Ok(_) => {
                    request.push(byte[0]);
                    if byte[0] == b'\n' {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        match behavior {
            Behavior::Garbage => {
                let _ = stream.write_all(b"not-json-at-all\n");
            }
            Behavior::WrongId => {
                let _ = stream.write_all(b"{\"id\":999999,\"ok\":true,\"result\":null}\n");
            }
            Behavior::CloseWithoutReply => {
                drop(stream);
            }
            Behavior::Silent => {
                thread::sleep(Duration::from_millis(400));
            }
        }
    }

    for (name, behavior, expected_code) in [
        ("garbage", Behavior::Garbage, "protocol_error"),
        ("wrong-id", Behavior::WrongId, "protocol_error"),
        ("closed", Behavior::CloseWithoutReply, "disconnected"),
        ("silent", Behavior::Silent, "timeout"),
    ] {
        let dir = temp.path().join(name);
        let (sender, receiver) = mpsc::channel();
        let thread_dir = dir.clone();
        let handle = thread::spawn(move || fake_server(thread_dir, behavior, sender));
        receiver.recv_timeout(Duration::from_secs(5)).expect("fake server ready");
        let mut client =
            TransportClient::connect_with_timeout(&dir, Duration::from_millis(150)).expect("connect fake");
        let error = client.request("ping", Value::Null).expect_err("fake server failure");
        assert_eq!(error.code(), expected_code, "case {name}: {error}");
        if expected_code == "timeout" {
            assert!(matches!(error, TransportError::Timeout { operation: "read", timeout_ms: 150 }));
        }
        drop(client);
        handle.join().expect("join fake server");
    }

    // Connecting to a directory without any socket reports server_unavailable.
    let empty_dir = temp.path().join("empty");
    private_run_dir(&empty_dir);
    let error = TransportClient::connect_with_timeout(&empty_dir, Duration::from_millis(200))
        .expect_err("no server listening");
    assert_eq!(error.code(), "server_unavailable");
    // A zero timeout is rejected before touching the endpoint.
    let error = TransportClient::connect_with_timeout(&empty_dir, Duration::ZERO)
        .expect_err("zero timeout rejected");
    assert_eq!(error.code(), "invalid_config");

    // Directly verify crate constants are what the helper configured.
    assert_eq!(DEFAULT_MAX_REQUEST_BYTES, 64 * 1024);
    let _ = TransportShutdown::new();
}
