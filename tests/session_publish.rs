//! T07-B artifact publisher tests: checksum-verified same-volume staging,
//! atomic replacement, busy/occupied targets, recovery and cross-process races.

use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use cutline::session::publish::{
    ArtifactPublisher, DIRECTORY_LOCK_FILE, PublishError, PublishOptions, STAGING_PREFIX,
    sha256_hex,
};
use serde_json::{Value, json};
use uuid::Uuid;

const HELPER_ENV: &str = "CUTLINE_PUBLISH_HELPER";
const ARGS_ENV: &str = "CUTLINE_PUBLISH_ARGS";
const HELPER_TEST: &str = "subprocess_helper";

#[cfg(unix)]
unsafe extern "C" {
    fn geteuid() -> u32;
}

#[cfg(unix)]
fn effective_uid() -> u32 {
    unsafe { geteuid() }
}

// ---------------------------------------------------------------------------
// Test readers
// ---------------------------------------------------------------------------

struct SlowReader {
    prefix: Vec<u8>,
    offset: usize,
    hold: bool,
}

impl Read for SlowReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.offset < self.prefix.len() {
            let take = (self.prefix.len() - self.offset).min(buffer.len());
            buffer[..take].copy_from_slice(&self.prefix[self.offset..self.offset + take]);
            self.offset += take;
            return Ok(take);
        }
        if self.hold {
            loop {
                thread::sleep(Duration::from_secs(1));
            }
        }
        Ok(0)
    }
}

struct PanicReader {
    prefix: Vec<u8>,
    offset: usize,
}

impl Read for PanicReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.offset < self.prefix.len() {
            let take = (self.prefix.len() - self.offset).min(buffer.len());
            buffer[..take].copy_from_slice(&self.prefix[self.offset..self.offset + take]);
            self.offset += take;
            return Ok(take);
        }
        panic!("模拟发布读取器崩溃");
    }
}

struct FailingReader {
    prefix: Vec<u8>,
    offset: usize,
}

impl Read for FailingReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.offset < self.prefix.len() {
            let take = (self.prefix.len() - self.offset).min(buffer.len());
            buffer[..take].copy_from_slice(&self.prefix[self.offset..self.offset + take]);
            self.offset += take;
            return Ok(take);
        }
        Err(io::Error::other("模拟源数据中断"))
    }
}

struct GateReader {
    receiver: mpsc::Receiver<Vec<u8>>,
    current: Vec<u8>,
    offset: usize,
}

impl Read for GateReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.offset >= self.current.len() {
            match self.receiver.recv() {
                Ok(chunk) => {
                    self.current = chunk;
                    self.offset = 0;
                }
                Err(_) => return Ok(0),
            }
            if self.current.is_empty() {
                return Ok(0);
            }
        }
        let take = (self.current.len() - self.offset).min(buffer.len());
        buffer[..take].copy_from_slice(&self.current[self.offset..self.offset + take]);
        self.offset += take;
        Ok(take)
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn payload_for(tag: u8, size: usize) -> Vec<u8> {
    let mut state: u32 = 0x9e37_79b9 ^ u32::from(tag);
    let mut data = Vec::with_capacity(size);
    for _ in 0..size {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        data.push(((state >> 24) as u8) ^ tag);
    }
    data
}

fn write_marker(path: &Path, bytes: &[u8]) {
    let temporary = path.with_file_name(format!(".marker-{}", Uuid::new_v4().simple()));
    fs::write(&temporary, bytes).expect("write marker temp");
    fs::rename(&temporary, path).expect("publish marker");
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
        if let Ok(bytes) = fs::read(path)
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
    let Some(status) = wait_child_with_timeout(&mut child, Duration::from_secs(30)) else {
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

/// Directory entries other than the Windows-only hidden lock file. Unix test
/// assertions stay strict (every entry is checked); Windows permits
/// `.cutline-publish.lock` because the stable std API has no directory flock.
fn visible_entry_names(directory: &Path) -> Vec<std::ffi::OsString> {
    let mut names: Vec<std::ffi::OsString> = fs::read_dir(directory)
        .expect("read directory")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name())
        .filter(|name| !(cfg!(windows) && name.to_str() == Some(DIRECTORY_LOCK_FILE)))
        .collect();
    names.sort();
    names
}

fn staging_entries(directory: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = fs::read_dir(directory)
        .expect("read directory")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(STAGING_PREFIX))
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    entries
}

fn wait_for_staging_file(
    directory: &Path,
    label: &str,
    min_len: u64,
    timeout: Duration,
) -> (PathBuf, u64) {
    let started = Instant::now();
    let prefix = format!("{STAGING_PREFIX}{label}-");
    loop {
        if let Ok(entries) = fs::read_dir(directory) {
            for entry in entries.filter_map(|entry| entry.ok()) {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if !name.starts_with(&prefix) || !ArtifactPublisher::is_owned_staging_name(&name) {
                    continue;
                }
                if let Ok(metadata) = fs::symlink_metadata(entry.path())
                    && metadata.file_type().is_file()
                    && metadata.len() >= min_len
                {
                    return (entry.path(), metadata.len());
                }
            }
        }
        if started.elapsed() >= timeout {
            panic!("timed out waiting for staging file with label {label}");
        }
        thread::sleep(Duration::from_millis(10));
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
        "publish_loop" => helper_publish_loop(&args),
        "slow_publish" => helper_slow_publish(&args),
        other => panic!("unknown publish helper mode {other}"),
    }
}

fn helper_publish_loop(args: &Value) {
    let target = PathBuf::from(args["target"].as_str().expect("target"));
    let result = PathBuf::from(args["result"].as_str().expect("result"));
    let barrier = PathBuf::from(args["barrier"].as_str().expect("barrier"));
    let tag = u8::try_from(args["tag"].as_u64().expect("tag")).expect("tag fits u8");
    let iterations = args["iterations"].as_u64().expect("iterations");
    let size = usize::try_from(args["size"].as_u64().expect("size")).expect("size fits usize");
    assert!(wait_for_file(&barrier, Duration::from_secs(20)));
    let data = payload_for(tag, size);
    let expected = sha256_hex(&data);
    for index in 0..iterations {
        let options = PublishOptions::new()
            .with_expected_sha256(expected.clone())
            .with_request_id(format!("loop-{tag}-{index}"))
            .with_stage_label("loop");
        match ArtifactPublisher::publish_bytes_with(&target, &data, options) {
            Ok(artifact) => {
                assert_eq!(artifact.sha256, expected);
                assert_eq!(artifact.bytes_written, data.len() as u64);
                assert!(artifact.replaced_existing);
            }
            Err(error) => {
                write_json_marker(
                    &result,
                    &json!({
                        "status": "error",
                        "iteration": index,
                        "code": error.code(),
                        "message": error.to_string(),
                    }),
                );
                return;
            }
        }
    }
    write_json_marker(
        &result,
        &json!({
            "status": "ok",
            "sha256": expected,
            "iterations": iterations,
            "size": size,
        }),
    );
}

fn helper_slow_publish(args: &Value) {
    let target = PathBuf::from(args["target"].as_str().expect("target"));
    let prefix_len =
        usize::try_from(args["prefix_len"].as_u64().expect("prefix_len")).expect("prefix len");
    let label = args["label"].as_str().expect("label").to_string();
    let request_id = args["request_id"].as_str().expect("request_id").to_string();
    let prefix = payload_for(0x55, prefix_len);
    let reader = SlowReader {
        prefix,
        offset: 0,
        hold: true,
    };
    let options = PublishOptions::new()
        .with_request_id(request_id)
        .with_stage_label(label);
    let outcome = ArtifactPublisher::publish_reader(&target, reader, options);
    // The parent is expected to kill this process while the reader sleeps.
    let result = PathBuf::from(args["result"].as_str().expect("result"));
    let payload = match outcome {
        Ok(artifact) => json!({"status": "ok", "sha256": artifact.sha256}),
        Err(error) => json!({"status": "error", "code": error.code(), "message": error.to_string()}),
    };
    write_json_marker(&result, &payload);
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn publish_bytes_verifies_checksum_and_replaces_atomically() {
    let temp = tempfile::tempdir().expect("tempdir");
    let output = temp.path().join("out");
    fs::create_dir(&output).expect("output dir");
    let target = output.join("artifact.bin");

    let first = payload_for(1, 40_000);
    let first_hash = sha256_hex(&first);
    let artifact = ArtifactPublisher::publish_bytes(&target, &first, Some(&first_hash.to_uppercase()))
        .expect("initial publish");
    assert_eq!(artifact.target, target);
    assert_eq!(artifact.bytes_written, first.len() as u64);
    assert_eq!(artifact.sha256, first_hash);
    assert!(!artifact.replaced_existing);
    assert_eq!(artifact.request_id, None);
    assert_eq!(fs::read(&target).expect("read target"), first);
    assert!(!artifact.staging_path.exists(), "staging path moved to target");
    let staging_name = artifact
        .staging_path
        .file_name()
        .and_then(|name| name.to_str())
        .expect("staging name");
    assert!(ArtifactPublisher::is_owned_staging_name(staging_name));
    assert!(staging_name.starts_with(".staging-artifact-"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::symlink_metadata(&target).expect("target metadata").permissions().mode() & 0o777,
            0o644
        );
    }
    assert_eq!(staging_entries(&output), Vec::<PathBuf>::new());

    // Second publish with explicit options replaces the file atomically.
    let second = payload_for(2, 55_000);
    let second_hash = sha256_hex(&second);
    let options = PublishOptions::new()
        .with_expected_sha256(second_hash.to_uppercase())
        .with_request_id("req-publish-2")
        .with_stage_label("export_1")
        .with_file_mode(0o600);
    let artifact = ArtifactPublisher::publish_bytes_with(&target, &second, options)
        .expect("replacement publish");
    assert!(artifact.replaced_existing);
    assert_eq!(artifact.sha256, second_hash);
    assert_eq!(artifact.request_id.as_deref(), Some("req-publish-2"));
    #[cfg(unix)]
    assert_eq!(artifact.file_mode, Some(0o600));
    #[cfg(not(unix))]
    assert_eq!(artifact.file_mode, None);
    assert_eq!(fs::read(&target).expect("read replaced target"), second);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::symlink_metadata(&target).expect("target metadata").permissions().mode() & 0o777,
            0o600
        );
    }
    let staging_name = artifact
        .staging_path
        .file_name()
        .and_then(|name| name.to_str())
        .expect("staging name");
    assert!(staging_name.starts_with(".staging-export_1-"));
    assert!(ArtifactPublisher::is_owned_staging_name(staging_name));
    assert!(!artifact.staging_path.exists());
    assert_eq!(staging_entries(&output), Vec::<PathBuf>::new());

    // overwrite=false refuses to replace an existing file.
    let third = payload_for(3, 1_000);
    let error = ArtifactPublisher::publish_bytes_with(
        &target,
        &third,
        PublishOptions::new().with_overwrite(false),
    )
    .expect_err("existing target with overwrite=false");
    assert_eq!(error.code(), "already_exists");
    assert!(!error.is_retryable());
    assert!(matches!(error, PublishError::AlreadyExists { .. }));
    assert_eq!(fs::read(&target).expect("old target intact"), second);
    assert_eq!(staging_entries(&output), Vec::<PathBuf>::new());

    // Mismatched checksum aborts before touching target and cleans staging.
    let wrong_expected = sha256_hex(b"different bytes");
    let error = ArtifactPublisher::publish_bytes(&target, &third, Some(&wrong_expected))
        .expect_err("checksum mismatch");
    assert_eq!(error.code(), "checksum_mismatch");
    assert!(!error.is_retryable());
    match &error {
        PublishError::ChecksumMismatch { expected, actual } => {
            assert_eq!(expected, &wrong_expected);
            assert_eq!(actual, &sha256_hex(&third));
        }
        other => panic!("unexpected error {other:?}"),
    }
    assert_eq!(fs::read(&target).expect("old target intact"), second);
    assert_eq!(staging_entries(&output), Vec::<PathBuf>::new());

    // Invalid checksums and options are rejected before any filesystem effect.
    let bad_checksums = [
        String::new(),
        "xyz".to_string(),
        "g".repeat(64),
        "a".repeat(63),
    ];
    for bad in &bad_checksums {
        let error = ArtifactPublisher::publish_bytes(&target, &third, Some(bad.as_str()))
            .expect_err("invalid checksum format");
        assert_eq!(error.code(), "invalid_checksum");
        assert_eq!(fs::read(&target).expect("old target intact"), second);
    }
    for options in [
        PublishOptions::new().with_request_id(" padded"),
        PublishOptions::new().with_request_id(""),
        PublishOptions::new().with_request_id("bad\nid"),
        PublishOptions::new().with_stage_label("bad-label"),
        PublishOptions::new().with_stage_label(""),
        PublishOptions::new().with_stage_label("x".repeat(25)),
        PublishOptions::new().with_file_mode(0o4755),
    ] {
        let error = ArtifactPublisher::publish_bytes_with(&target, &third, options)
            .expect_err("invalid options");
        assert_eq!(error.code(), "invalid_options");
        assert_eq!(fs::read(&target).expect("old target intact"), second);
    }
    assert_eq!(staging_entries(&output), Vec::<PathBuf>::new());

    // overwrite=false succeeds when the target does not exist yet.
    let fresh = output.join("fresh.bin");
    let artifact = ArtifactPublisher::publish_bytes_with(
        &fresh,
        &third,
        PublishOptions::new().with_overwrite(false).with_stage_label("fresh"),
    )
    .expect("fresh publish");
    assert!(!artifact.replaced_existing);
    assert_eq!(fs::read(&fresh).expect("fresh content"), third);
}

#[test]
fn publish_file_and_reader_errors_preserve_old_target_and_cleanup() {
    let temp = tempfile::tempdir().expect("tempdir");
    let output = temp.path().join("out");
    fs::create_dir(&output).expect("output dir");
    let target = output.join("version.bin");
    let old = payload_for(10, 20_000);
    ArtifactPublisher::publish_bytes(&target, &old, None).expect("seed target");

    // publish_file copies source through staging and checks the checksum.
    let source = temp.path().join("source.bin");
    let source_bytes = payload_for(11, 70_000);
    fs::write(&source, &source_bytes).expect("write source");
    let source_hash = sha256_hex(&source_bytes);
    let artifact = ArtifactPublisher::publish_file(&source, &target, Some(&source_hash))
        .expect("publish file");
    assert!(artifact.replaced_existing);
    assert_eq!(artifact.sha256, source_hash);
    assert_eq!(fs::read(&target).expect("target content"), source_bytes);
    assert_eq!(fs::read(&source).expect("source unchanged"), source_bytes);
    assert_eq!(
        visible_entry_names(&output),
        vec![std::ffi::OsString::from("version.bin")]
    );

    // Missing source, directory source and checksum mismatch leave target intact.
    let missing = temp.path().join("missing.bin");
    let error = ArtifactPublisher::publish_file(&missing, &target, None)
        .expect_err("missing source");
    assert_eq!(error.code(), "source_missing");
    assert_eq!(fs::read(&target).expect("target intact"), source_bytes);
    let source_dir = temp.path().join("source-dir");
    fs::create_dir(&source_dir).expect("source dir");
    let error = ArtifactPublisher::publish_file(&source_dir, &target, None)
        .expect_err("directory source");
    assert_eq!(error.code(), "source_not_file");
    let error = ArtifactPublisher::publish_file(&source, &target, Some(&sha256_hex(b"nope")))
        .expect_err("file checksum mismatch");
    assert_eq!(error.code(), "checksum_mismatch");
    assert_eq!(fs::read(&target).expect("target intact"), source_bytes);
    assert_eq!(staging_entries(&output), Vec::<PathBuf>::new());

    // Source and target may be the same file: the source is staged first.
    let artifact = ArtifactPublisher::publish_file(&target, &target, None)
        .expect("publish file onto itself");
    assert!(artifact.replaced_existing);
    assert_eq!(artifact.sha256, source_hash);
    assert_eq!(fs::read(&target).expect("target content"), source_bytes);

    // Reader failing mid-stream preserves the old target and leaves no staging.
    let failing = FailingReader {
        prefix: payload_for(12, 10_000),
        offset: 0,
    };
    let error = ArtifactPublisher::publish_reader(&target, failing, PublishOptions::new())
        .expect_err("reader failure");
    assert_eq!(error.code(), "source_io");
    assert!(!error.is_retryable());
    assert_eq!(fs::read(&target).expect("old target preserved"), source_bytes);
    assert_eq!(staging_entries(&output), Vec::<PathBuf>::new());

    // Target occupied by a directory: retryable busy error, directory untouched.
    let occupied = output.join("occupied");
    fs::create_dir(&occupied).expect("occupying directory");
    fs::write(occupied.join("inside.txt"), b"inside").expect("inside file");
    let error = ArtifactPublisher::publish_bytes(&occupied, b"overwrite attempt", None)
        .expect_err("directory occupancy");
    assert_eq!(error.code(), "target_busy");
    assert!(error.is_retryable());
    assert!(matches!(error, PublishError::TargetBusy { .. }));
    assert!(occupied.is_dir());
    assert_eq!(fs::read(occupied.join("inside.txt")).expect("inside intact"), b"inside");
    assert_eq!(staging_entries(&output), Vec::<PathBuf>::new());

    // Read-only target file: retryable busy error, old bytes preserved.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let readonly_target = output.join("readonly-target.bin");
        fs::write(&readonly_target, b"readonly-old").expect("readonly target");
        fs::set_permissions(&readonly_target, fs::Permissions::from_mode(0o444))
            .expect("chmod target 0444");
        let error = ArtifactPublisher::publish_bytes(&readonly_target, b"new-data", None)
            .expect_err("read-only target");
        assert_eq!(error.code(), "target_busy", "unexpected: {error}");
        assert!(error.is_retryable());
        assert_eq!(fs::read(&readonly_target).expect("readonly content intact"), b"readonly-old");
        assert_eq!(staging_entries(&output), Vec::<PathBuf>::new());
        fs::set_permissions(&readonly_target, fs::Permissions::from_mode(0o644))
            .expect("restore target mode");
    }

    // Symlink target is refused; neither the link nor the victim is touched.
    #[cfg(unix)]
    {
        let victim = temp.path().join("victim.bin");
        fs::write(&victim, b"victim-content").expect("victim");
        let link = output.join("link.bin");
        std::os::unix::fs::symlink(&victim, &link).expect("target symlink");
        let error = ArtifactPublisher::publish_bytes(&link, b"new", None)
            .expect_err("symlink target");
        assert_eq!(error.code(), "target_unsafe");
        assert!(!error.is_retryable());
        assert!(fs::symlink_metadata(&link).expect("link").file_type().is_symlink());
        assert_eq!(fs::read(&victim).expect("victim intact"), b"victim-content");
        assert_eq!(staging_entries(&output), Vec::<PathBuf>::new());
        fs::remove_file(&link).expect("remove link");
    }

    // Missing parent, non-directory parent and invalid target path shapes.
    let missing_parent = temp.path().join("absent").join("file.bin");
    let error = ArtifactPublisher::publish_bytes(&missing_parent, b"x", None)
        .expect_err("missing parent");
    assert_eq!(error.code(), "parent_missing");
    assert!(!missing_parent.exists());
    let parent_file = temp.path().join("parent-file");
    fs::write(&parent_file, b"not a dir").expect("parent file");
    let error = ArtifactPublisher::publish_bytes(&parent_file.join("child.bin"), b"x", None)
        .expect_err("parent not directory");
    assert_eq!(error.code(), "parent_not_directory");
    for invalid in [PathBuf::from(""), temp.path().join("..")] {
        if let Err(error) = ArtifactPublisher::publish_bytes(&invalid, b"x", None) {
            assert_eq!(error.code(), "invalid_target");
        }
    }
    let error = ArtifactPublisher::publish_bytes(temp.path(), b"x", None)
        .expect_err("existing directory target");
    assert_eq!(error.code(), "target_busy");

    // Read-only parent directory (non-root only; root ignores Unix modes).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if effective_uid() != 0 {
            let readonly = temp.path().join("readonly");
            fs::create_dir(&readonly).expect("readonly dir");
            let inside = readonly.join("old.bin");
            fs::write(&inside, b"old-in-readonly").expect("old file");
            fs::set_permissions(&readonly, fs::Permissions::from_mode(0o555))
                .expect("chmod 0555");
            let error = ArtifactPublisher::publish_bytes(&inside, b"new-data", None)
                .expect_err("read-only parent");
            assert_eq!(error.code(), "target_busy", "unexpected: {error}");
            assert!(error.is_retryable());
            assert_eq!(fs::read(&inside).expect("old content intact"), b"old-in-readonly");
            assert!(inside.is_file());
            fs::set_permissions(&readonly, fs::Permissions::from_mode(0o755))
                .expect("restore dir mode");
            let entries: Vec<_> = fs::read_dir(&readonly)
                .expect("read readonly dir")
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name())
                .collect();
            assert_eq!(entries, vec![std::ffi::OsString::from("old.bin")]);
        }
    }
}

#[test]
fn staging_file_is_private_while_streaming_and_final_mode_is_applied() {
    let temp = tempfile::tempdir().expect("tempdir");
    let output = temp.path().join("out");
    fs::create_dir(&output).expect("output dir");
    let target = output.join("streamed.bin");
    fs::write(&target, b"old-streamed").expect("old target");

    let (sender, receiver) = mpsc::channel();
    let options = PublishOptions::new()
        .with_request_id("stream-req")
        .with_stage_label("stream")
        .with_file_mode(0o640);
    let target_for_thread = target.clone();
    let worker = thread::spawn(move || {
        ArtifactPublisher::publish_reader(
            &target_for_thread,
            GateReader {
                receiver,
                current: Vec::new(),
                offset: 0,
            },
            options,
        )
    });
    let first_chunk = payload_for(20, 4_096);
    sender.send(first_chunk.clone()).expect("send first chunk");
    let (stage_path, stage_len) =
        wait_for_staging_file(&output, "stream", first_chunk.len() as u64, Duration::from_secs(10));
    assert_eq!(stage_len, first_chunk.len() as u64);
    #[cfg(not(windows))]
    assert_eq!(fs::read(&stage_path).expect("stage bytes"), first_chunk);
    #[cfg(windows)]
    {
        // Windows locks block reads through a second handle. Verify exclusion
        // now and the full contents below after the replacement.
        let observer = fs::File::open(&stage_path).unwrap();
        assert!(matches!(observer.try_lock(), Err(fs::TryLockError::WouldBlock)));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::symlink_metadata(&stage_path)
                .expect("stage metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "staging file must be private while being written"
        );
    }
    // Old target remains readable while the new version is half written.
    assert_eq!(fs::read(&target).expect("old target readable"), b"old-streamed");
    let second_chunk = payload_for(21, 70_000);
    sender.send(second_chunk.clone()).expect("send second chunk");
    drop(sender);
    let artifact = worker.join().expect("join worker").expect("publish streamed");
    let mut expected = first_chunk;
    expected.extend_from_slice(&second_chunk);
    assert_eq!(artifact.bytes_written, expected.len() as u64);
    assert_eq!(artifact.sha256, sha256_hex(&expected));
    assert!(artifact.replaced_existing);
    assert_eq!(fs::read(&target).expect("final target"), expected);
    assert!(!stage_path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::symlink_metadata(&target).expect("target metadata").permissions().mode() & 0o777,
            0o640
        );
    }
    assert_eq!(staging_entries(&output), Vec::<PathBuf>::new());
}

#[cfg(windows)]
#[test]
fn directory_lock_cannot_be_replaced_by_a_published_artifact() {
    let temp = tempfile::tempdir().unwrap();
    ArtifactPublisher::publish_bytes(&temp.path().join("out.bin"), b"output", None).unwrap();
    for name in [DIRECTORY_LOCK_FILE.to_string(), DIRECTORY_LOCK_FILE.to_uppercase()] {
        let result = ArtifactPublisher::publish_bytes(&temp.path().join(name), b"conflict", None);
        assert!(matches!(result, Err(PublishError::InvalidTarget(_))));
    }
    assert!(fs::read(temp.path().join(DIRECTORY_LOCK_FILE)).unwrap().is_empty());
}

#[test]
fn recovery_only_removes_unlocked_owned_staging_files() {
    let temp = tempfile::tempdir().expect("tempdir");
    let output = temp.path().join("out");
    fs::create_dir(&output).expect("output dir");

    let stale = output.join(".staging-artifact-0000000000000000-0123456789abcdef0123456789abcdef.tmp");
    fs::write(&stale, b"stale-staging").expect("stale staging");
    let active_path =
        output.join(".staging-artifact-1111111111111111-0123456789abcdef0123456789abcde0.tmp");
    let mut active_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&active_path)
        .expect("active staging");
    active_file.write_all(b"active-staging").expect("write active");
    active_file.try_lock().expect("lock active staging");

    let unknown = output.join(".staging-user-notes.tmp");
    fs::write(&unknown, b"user data").expect("unknown staging-like file");
    let victim = temp.path().join("victim.txt");
    fs::write(&victim, b"victim").expect("victim");
    #[cfg(unix)]
    let owned_link = output.join(".staging-artifact-2222222222222222-0123456789abcdef0123456789abcde2.tmp");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&victim, &owned_link).expect("owned-name symlink");
    let owned_dir = output.join(".staging-artifact-3333333333333333-0123456789abcdef0123456789abcde3.tmp");
    fs::create_dir(&owned_dir).expect("owned-name directory");
    fs::write(owned_dir.join("child.txt"), b"child").expect("dir child");
    let (hardlink_source, hardlink_alias) = {
        let hardlink_source = output.join("hardlink-source.txt");
        fs::write(&hardlink_source, b"hardlinked").expect("hardlink source");
        let hardlink_alias =
            output.join(".staging-artifact-4444444444444444-0123456789abcdef0123456789abcde4.tmp");
        fs::hard_link(&hardlink_source, &hardlink_alias).expect("owned-name hard link");
        (hardlink_source, hardlink_alias)
    };
    let unrelated = output.join("keep.txt");
    fs::write(&unrelated, b"keep me").expect("unrelated file");
    let dotfile = output.join(".DS_Store");
    fs::write(&dotfile, b"finder metadata").expect("DS_Store");

    let report = ArtifactPublisher::recover(&output).expect("recover");
    assert_eq!(report.directory, output);
    assert_eq!(report.removed, vec![stale.clone()]);
    assert_eq!(report.active, vec![active_path.clone()]);
    assert!(!stale.exists());
    assert!(active_path.is_file());
    // Windows enforces byte-range locks against other handles, even in the
    // same process. Read via the handle that holds the lock.
    std::io::Seek::rewind(&mut active_file).unwrap();
    let mut active_content = Vec::new();
    active_file.read_to_end(&mut active_content).unwrap();
    assert_eq!(active_content, b"active-staging");
    let skipped: Vec<(PathBuf, &str)> = report
        .skipped
        .iter()
        .map(|entry| (entry.path.clone(), entry.reason.as_str()))
        .collect();
    assert!(skipped.contains(&(unknown.clone(), "name_not_owned")));
    assert!(skipped.contains(&(owned_dir.clone(), "not_regular_file")));
    assert!(skipped.contains(&(hardlink_alias.clone(), "multiple_links")));
    #[cfg(unix)]
    assert!(skipped.contains(&(owned_link.clone(), "not_regular_file")));
    let expected_skipped = if cfg!(unix) { 4 } else { 3 };
    assert_eq!(report.skipped.len(), expected_skipped);
    assert!(unknown.is_file());
    assert!(owned_dir.is_dir());
    assert_eq!(fs::read(owned_dir.join("child.txt")).expect("dir child"), b"child");
    assert_eq!(fs::read(&victim).expect("victim intact"), b"victim");
    assert_eq!(fs::read(&hardlink_source).expect("hardlink source"), b"hardlinked");
    assert_eq!(fs::read(&hardlink_alias).expect("hardlink alias"), b"hardlinked");
    assert_eq!(fs::read(&unrelated).expect("unrelated intact"), b"keep me");
    assert_eq!(fs::read(&dotfile).expect("dotfile intact"), b"finder metadata");
    assert!(!report.is_clean());

    // Another parallel test may fork while the file is open. Release the
    // shared open-file-description lock even before that child reaches exec.
    active_file.unlock().expect("release active staging lock");
    drop(active_file);
    let report = ArtifactPublisher::recover(&output).expect("recover after release");
    assert_eq!(report.removed, vec![active_path.clone()]);
    assert!(report.active.is_empty());
    assert!(!active_path.exists());
    assert_eq!(report.skipped.len(), expected_skipped);

    // A regular publish performs best-effort recovery of stale owned staging
    // files while leaving unknown/skipped entries untouched.
    let stale_next = output.join(".staging-artifact-5555555555555555-0123456789abcdef0123456789abcde5.tmp");
    fs::write(&stale_next, b"stale again").expect("second stale staging");
    let target = output.join("target.bin");
    let payload = payload_for(30, 12_000);
    ArtifactPublisher::publish_bytes(&target, &payload, None).expect("publish with stale cleanup");
    assert!(!stale_next.exists(), "next publish cleans stale owned staging");
    assert_eq!(fs::read(&target).expect("target"), payload);
    assert!(unknown.is_file());
    assert!(owned_dir.is_dir());
    assert!(hardlink_alias.is_file());
    #[cfg(unix)]
    {
        assert!(fs::symlink_metadata(&owned_link).expect("link").file_type().is_symlink());
        assert_eq!(fs::read(&victim).expect("victim intact"), b"victim");
    }
    let final_report = ArtifactPublisher::recover(&output).expect("final recover");
    assert!(final_report.removed.is_empty());
    assert_eq!(final_report.skipped.len(), expected_skipped);
}

#[test]
fn concurrent_process_publishers_always_expose_one_complete_version() {
    let temp = tempfile::tempdir().expect("tempdir");
    let output = temp.path().join("out");
    fs::create_dir(&output).expect("output dir");
    let target = output.join("shared.bin");
    let old = payload_for(40, 128 * 1024);
    ArtifactPublisher::publish_bytes(&target, &old, None).expect("seed old version");

    let payload_a = payload_for(41, 128 * 1024);
    let payload_b = payload_for(42, 128 * 1024);
    assert_ne!(payload_a, payload_b);
    let iterations = 10;
    let barrier = temp.path().join("barrier");
    let result_a = temp.path().join("result-a.json");
    let result_b = temp.path().join("result-b.json");
    let child_a = spawn_helper(
        "publish_loop",
        &json!({
            "target": target,
            "tag": 41,
            "iterations": iterations,
            "size": 128 * 1024,
            "barrier": barrier,
            "result": result_a,
        }),
    );
    let child_b = spawn_helper(
        "publish_loop",
        &json!({
            "target": target,
            "tag": 42,
            "iterations": iterations,
            "size": 128 * 1024,
            "barrier": barrier,
            "result": result_b,
        }),
    );
    let pid_a = child_a.id();
    let pid_b = child_b.id();
    write_marker(&barrier, b"go");

    let mut child_a = child_a;
    let mut child_b = child_b;
    let mut reads = 0u32;
    let mut saw_old = false;
    let mut saw_a = false;
    let mut saw_b = false;
    let mut done_a = false;
    let mut done_b = false;
    let deadline = Instant::now() + Duration::from_secs(30);
    while (!done_a || !done_b) && Instant::now() < deadline {
        if !done_a {
            done_a = child_a.try_wait().expect("poll publisher A").is_some();
        }
        if !done_b {
            done_b = child_b.try_wait().expect("poll publisher B").is_some();
        }
        let observed = fs::read(&target).expect("target always readable");
        reads += 1;
        if observed == old {
            saw_old = true;
        } else if observed == payload_a {
            saw_a = true;
        } else if observed == payload_b {
            saw_b = true;
        } else {
            panic!(
                "observed torn/unknown target version ({} bytes, sha256 {})",
                observed.len(),
                sha256_hex(&observed)
            );
        }
        // MoveFileExW can only replace a closed destination. Leave an
        // interval between reads instead of starving both writers on Windows.
        #[cfg(windows)]
        thread::sleep(Duration::from_millis(1));
    }
    assert!(done_a && done_b, "publisher children did not finish in time");
    finish_child(child_a, "publisher A");
    finish_child(child_b, "publisher B");
    let value_a = wait_for_json(&result_a, Duration::from_secs(5));
    let value_b = wait_for_json(&result_b, Duration::from_secs(5));
    assert_eq!(value_a["status"], "ok", "publisher A: {value_a}");
    assert_eq!(value_b["status"], "ok", "publisher B: {value_b}");
    assert_eq!(value_a["sha256"], json!(sha256_hex(&payload_a)));
    assert_eq!(value_b["sha256"], json!(sha256_hex(&payload_b)));
    assert!(reads > 0);
    assert!(saw_a || saw_b, "at least one new version must be observed");
    let _ = (saw_old, saw_a, saw_b);

    let final_bytes = fs::read(&target).expect("final target");
    assert!(
        final_bytes == payload_a || final_bytes == payload_b,
        "final target must equal exactly one publisher's complete payload"
    );
    assert_eq!(
        final_bytes.len(),
        payload_a.len(),
        "final target length is complete"
    );
    let report = ArtifactPublisher::recover(&output).expect("recover after concurrent publish");
    assert!(
        report.is_clean(),
        "no staging leftovers expected after concurrent publishes: {report:?}"
    );
    assert!(!staging_entries(&output).iter().any(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(ArtifactPublisher::is_owned_staging_name)
    }));
    println!(
        "[publish-race] publishers pid={pid_a} and pid={pid_b} ran {iterations} replacements each on one target; parent observed {} reads (old={saw_old}, A={saw_a}, B={saw_b}) none torn; final sha256={}",
        reads,
        sha256_hex(&final_bytes)
    );
}

#[test]
fn crashed_publisher_mid_write_preserves_old_target_and_recovers() {
    let temp = tempfile::tempdir().expect("tempdir");
    let output = temp.path().join("out");
    fs::create_dir(&output).expect("output dir");
    let target = output.join("version.bin");
    let old = payload_for(50, 30_000);
    ArtifactPublisher::publish_bytes(&target, &old, None).expect("seed old version");
    let prefix_len = 128 * 1024;

    // First crash: killed while staging half of the new file.
    let result = temp.path().join("slow-result.json");
    let child = spawn_helper(
        "slow_publish",
        &json!({
            "target": target,
            "prefix_len": prefix_len,
            "label": "slow",
            "request_id": "crash-req",
            "result": result,
        }),
    );
    let (stale_stage, staged_len) =
        wait_for_staging_file(&output, "slow", prefix_len as u64, Duration::from_secs(20));
    assert!(staged_len >= prefix_len as u64);
    let child_pid = child.id();
    let status = kill_child(child, "slow publisher");
    assert!(!status.success());
    assert_eq!(fs::read(&target).expect("old target still readable"), old);
    assert!(stale_stage.is_file(), "killed publisher leaves its staging file");
    assert!(staged_len >= prefix_len as u64);
    let stale_name = stale_stage
        .file_name()
        .and_then(|name| name.to_str())
        .expect("stale name");
    assert!(ArtifactPublisher::is_owned_staging_name(stale_name));
    assert!(stale_name.starts_with(".staging-slow-"));
    let staged_metadata = fs::symlink_metadata(&stale_stage).expect("stale metadata");
    assert!(staged_metadata.file_type().is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(staged_metadata.permissions().mode() & 0o777, 0o600);
    }

    // Explicit recovery removes only the stale staging file; old target stays.
    let report = ArtifactPublisher::recover(&output).expect("recover stale staging");
    assert_eq!(report.removed, vec![stale_stage.clone()]);
    assert!(report.active.is_empty());
    assert!(report.skipped.is_empty());
    assert!(!stale_stage.exists());
    assert_eq!(fs::read(&target).expect("old target intact after recover"), old);
    assert!(!result.exists(), "killed child never returned (pid {child_pid})");

    // Second crash: next normal publish cleans the leftover staging file as a
    // side effect before installing the new complete version.
    let result_second = temp.path().join("slow-result-2.json");
    let child = spawn_helper(
        "slow_publish",
        &json!({
            "target": target,
            "prefix_len": prefix_len,
            "label": "slow",
            "request_id": "crash-req-2",
            "result": result_second,
        }),
    );
    let (stale_second, _) =
        wait_for_staging_file(&output, "slow", prefix_len as u64, Duration::from_secs(20));
    let status = kill_child(child, "second slow publisher");
    assert!(!status.success());
    assert_eq!(fs::read(&target).expect("old target intact after second crash"), old);
    assert!(stale_second.is_file());
    let new_payload = payload_for(51, 90_000);
    let new_hash = sha256_hex(&new_payload);
    let artifact = ArtifactPublisher::publish_bytes(&target, &new_payload, Some(&new_hash))
        .expect("publish after crash");
    assert!(artifact.replaced_existing);
    assert_eq!(artifact.sha256, new_hash);
    assert_eq!(fs::read(&target).expect("new target"), new_payload);
    assert!(
        !stale_second.exists(),
        "next publish cleans stale owned staging from the prior crash"
    );
    let report = ArtifactPublisher::recover(&output).expect("recover clean");
    assert!(report.is_clean(), "unexpected leftovers: {report:?}");
    let names = visible_entry_names(&output);
    assert_eq!(names, vec![std::ffi::OsString::from("version.bin")]);
    println!(
        "[publish-crash] killed pid={child_pid} mid-write; stale stage len={staged_len} preserved old target; explicit recover removed 1 file; second killed mid-write cleaned by next publish; final sha256={new_hash}"
    );
}

#[test]
fn reader_panic_unwinds_guard_and_removes_staging_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    let output = temp.path().join("out");
    fs::create_dir(&output).expect("output dir");
    let target = output.join("version.bin");
    fs::write(&target, b"old-target-before-panic").expect("seed target");

    let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ArtifactPublisher::publish_reader(
            &target,
            PanicReader {
                prefix: payload_for(60, 7_000),
                offset: 0,
            },
            PublishOptions::new()
                .with_request_id("panic-req")
                .with_stage_label("panic"),
        )
    }));
    assert!(panic_result.is_err(), "reader panic must propagate to the caller");
    assert_eq!(
        fs::read(&target).expect("old target preserved"),
        b"old-target-before-panic"
    );
    assert_eq!(
        staging_entries(&output),
        Vec::<PathBuf>::new(),
        "StagingGuard must remove partial staging file on unwind"
    );

    // Panic on the very first read also leaves no empty staging file behind.
    struct ImmediatePanic;
    impl Read for ImmediatePanic {
        fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
            panic!("immediate panic");
        }
    }
    let immediate = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ArtifactPublisher::publish_reader(&target, ImmediatePanic, PublishOptions::new())
    }));
    assert!(immediate.is_err());
    assert_eq!(fs::read(&target).expect("old target preserved"), b"old-target-before-panic");
    assert_eq!(staging_entries(&output), Vec::<PathBuf>::new());

    // The directory remains usable after both unwinds.
    let next = payload_for(61, 5_000);
    let artifact =
        ArtifactPublisher::publish_bytes(&target, &next, None).expect("publish after panics");
    assert!(artifact.replaced_existing);
    assert_eq!(fs::read(&target).expect("new target"), next);
    assert_eq!(
        visible_entry_names(&output),
        vec![std::ffi::OsString::from("version.bin")]
    );
    println!("[publish-panic] reader panics unwound; old target preserved; staging cleaned; next publish succeeded");
}

#[test]
fn auto_recovery_excludes_target_with_staging_like_name() {
    let temp = tempfile::tempdir().expect("tempdir");
    let output = temp.path().join("out");
    fs::create_dir(&output).expect("output dir");
    let target_name =
        ".staging-artifact-aaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.tmp";
    let target = output.join(target_name);
    assert!(ArtifactPublisher::is_owned_staging_name(target_name));
    fs::write(&target, b"old-artifact").expect("seed target with staging-like name");
    let other_stale =
        output.join(".staging-artifact-cccccccccccccccc-dddddddddddddddddddddddddddddddd.tmp");
    fs::write(&other_stale, b"real stale staging").expect("other stale staging");

    let new_bytes = payload_for(70, 4_096);
    let error = ArtifactPublisher::publish_bytes_with(
        &target,
        &new_bytes,
        PublishOptions::new().with_overwrite(false),
    )
    .expect_err("existing staging-like target must report already_exists");
    assert_eq!(error.code(), "already_exists");
    assert_eq!(
        fs::read(&target).expect("target staging-like file preserved"),
        b"old-artifact",
        "automatic recovery must not delete the publish target"
    );
    assert!(!other_stale.exists(), "automatic recovery still cleans other stale staging");
    assert_eq!(staging_entries(&output), vec![target.clone()]);

    let artifact = ArtifactPublisher::publish_bytes(&target, &new_bytes, None)
        .expect("overwrite staging-like target");
    assert!(artifact.replaced_existing);
    assert_eq!(artifact.sha256, sha256_hex(&new_bytes));
    assert_eq!(fs::read(&target).expect("new target"), new_bytes);
    assert_eq!(
        staging_entries(&output),
        vec![target.clone()],
        "only the final target remains (its name intentionally matches staging pattern)"
    );
    println!(
        "[publish-target-name] staging-like target kept on overwrite=false and atomically replaced on overwrite=true; auto-recovery excluded target"
    );
}

#[test]
fn case_alias_staging_like_target_is_never_deleted_by_auto_recovery() {
    let temp = tempfile::tempdir().expect("tempdir");
    let output = temp.path().join("out");
    fs::create_dir(&output).expect("output dir");
    let lower_name = ".staging-artifact-0123456789abcdef-0123456789abcdef0123456789abcdef.tmp";
    let upper_name = ".staging-ARTIFACT-0123456789abcdef-0123456789abcdef0123456789abcdef.tmp";
    let on_disk = output.join(lower_name);
    let alias = output.join(upper_name);
    let sentinel = b"case-alias-sentinel";
    fs::write(&on_disk, sentinel).expect("write on-disk sentinel");
    assert!(ArtifactPublisher::is_owned_staging_name(lower_name));
    assert!(ArtifactPublisher::is_owned_staging_name(upper_name));

    // On default macOS APFS (case-insensitive) the differently-cased alias
    // resolves to the same directory entry.
    let case_insensitive = fs::metadata(&alias).is_ok();
    if case_insensitive {
        let replacement = b"replacement-through-case-alias";
        let error = ArtifactPublisher::publish_bytes_with(
            &alias,
            replacement,
            PublishOptions::new().with_overwrite(false),
        )
        .expect_err("case-alias existing target must return already_exists");
        assert_eq!(error.code(), "already_exists", "unexpected: {error}");
        assert_eq!(
            fs::read(&on_disk).expect("on-disk target preserved"),
            sentinel
        );
        assert_eq!(fs::read(&alias).expect("alias target preserved"), sentinel);
        let names = visible_entry_names(&output);
        assert_eq!(names.len(), 1, "target must not be deleted: {names:?}");

        let artifact = ArtifactPublisher::publish_bytes_with(
            &alias,
            replacement,
            PublishOptions::new(),
        )
        .expect("overwrite case-alias target");
        assert!(artifact.replaced_existing);
        assert_eq!(artifact.sha256, sha256_hex(replacement));
        assert_eq!(fs::read(&alias).expect("alias sees new bytes"), replacement);
        let names = visible_entry_names(&output);
        assert_eq!(names.len(), 1, "only one final entry remains: {names:?}");
        let final_path = output.join(&names[0]);
        assert_eq!(
            fs::read(&final_path).expect("final entry bytes"),
            replacement
        );
        println!(
            "[publish-case] case-insensitive FS: alias target preserved on overwrite=false and replaced on overwrite=true; final entry={}",
            names[0].to_string_lossy()
        );
    } else {
        // Case-sensitive filesystem: the alias is a genuinely different path;
        // the lowercase staging-named file is ordinary stale staging.
        let replacement = b"replacement-on-case-sensitive";
        let artifact = ArtifactPublisher::publish_bytes_with(
            &alias,
            replacement,
            PublishOptions::new().with_overwrite(false),
        )
        .expect("fresh alias path publishes");
        assert!(!artifact.replaced_existing);
        assert!(!on_disk.exists(), "stale staging-looking file auto-recovered");
        assert_eq!(fs::read(&alias).expect("alias target bytes"), replacement);
        println!(
            "[publish-case] case-sensitive FS: alias branch skipped; stale staging file recovered and alias published"
        );
    }

    // Public explicit recover still removes strictly named staging files.
    let recover_dir = temp.path().join("explicit-recover");
    fs::create_dir(&recover_dir).expect("recover dir");
    let owned = recover_dir.join(lower_name);
    fs::write(&owned, b"leftover-owned-staging").expect("owned staging file");
    let report = ArtifactPublisher::recover(&recover_dir).expect("explicit recover");
    assert_eq!(report.removed, vec![owned.clone()]);
    assert!(report.active.is_empty());
    assert!(report.skipped.is_empty());
    assert!(!owned.exists());
    println!("[publish-case] explicit recover(dir) still removed strict staging-like file");
}
