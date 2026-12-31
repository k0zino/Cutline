//! T07-B cross-process workspace lease tests.
//!
//! Every contention/crash case uses real child processes spawned from the
//! current test binary (the ignored `subprocess_helper` test). Child stdout is
//! discarded; coordination uses files inside isolated temporary directories.

use std::{
    io::Read as _,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use cutline::{
    project::{Project, Revision},
    session::{
        CommitRequest, COMMIT_LEDGER_FILE,
        lease::{LEASE_DIR, WorkspaceLease},
    },
    store::Store,
    time::Rate,
};
use serde_json::{Value, json};
use uuid::Uuid;

const HELPER_ENV: &str = "CUTLINE_LEASE_HELPER";
const ARGS_ENV: &str = "CUTLINE_LEASE_ARGS";
const HELPER_TEST: &str = "subprocess_helper";

// ---------------------------------------------------------------------------
// Parent-side helpers
// ---------------------------------------------------------------------------

fn write_marker(path: &Path, bytes: &[u8]) {
    let temporary = path.with_file_name(format!(".marker-{}", Uuid::new_v4().simple()));
    std::fs::write(&temporary, bytes).expect("write marker temp");
    std::fs::rename(&temporary, path).expect("publish marker");
}

fn write_json_marker(path: &Path, value: &Value) {
    write_marker(path, serde_json::to_string(value).expect("serialize marker").as_bytes());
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

fn wait_child_with_timeout(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let started = Instant::now();
    loop {
        match child.try_wait().expect("poll child") {
            Some(status) => return Some(status),
            None if started.elapsed() >= timeout => return None,
            None => thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn finish_child(mut child: Child, label: &str) -> std::process::Output {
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
    std::process::Output {
        status,
        stdout: Vec::new(),
        stderr: stderr.into_bytes(),
    }
}

fn kill_child(mut child: Child, label: &str) -> std::process::ExitStatus {
    assert!(
        child.try_wait().expect("poll helper before kill").is_none(),
        "helper {label} exited before it was killed"
    );
    child.kill().expect("kill helper");
    child.wait().expect("reap killed helper")
}

fn commit_args(
    data_dir: &Path,
    project_id: Uuid,
    request_id: &str,
    expected_parent: Option<Uuid>,
    content: &Value,
    revision_id: Uuid,
    silent: bool,
    result: &Path,
) -> Value {
    json!({
        "data_dir": data_dir,
        "project_id": project_id.to_string(),
        "request_id": request_id,
        "expected_parent": expected_parent.map(|id| id.to_string()),
        "content": content,
        "revision_id": revision_id.to_string(),
        "silent": silent,
        "result": result,
    })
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
        "hold" => helper_hold(&args),
        "hold_forever" => helper_hold_forever(&args),
        "race" => helper_race(&args),
        "commit" => helper_commit(&args),
        other => panic!("unknown lease helper mode {other}"),
    }
}

fn helper_hold(args: &Value) {
    let dir = PathBuf::from(args["dir"].as_str().expect("dir"));
    let ready = PathBuf::from(args["ready"].as_str().expect("ready"));
    let release = PathBuf::from(args["release"].as_str().expect("release"));
    let released = PathBuf::from(args["released"].as_str().expect("released"));
    let lease = WorkspaceLease::try_acquire(&dir).expect("helper hold acquire");
    write_json_marker(
        &ready,
        &json!({
            "pid": std::process::id(),
            "lease_id": lease.lease_id(),
            "owner": lease.owner(),
            "path": lease.path(),
        }),
    );
    assert!(
        wait_for_file(&release, Duration::from_secs(20)),
        "helper hold timed out waiting for release"
    );
    drop(lease);
    write_marker(&released, b"released");
}

fn helper_hold_forever(args: &Value) {
    let dir = PathBuf::from(args["dir"].as_str().expect("dir"));
    let ready = PathBuf::from(args["ready"].as_str().expect("ready"));
    let lease = WorkspaceLease::try_acquire(&dir).expect("helper hold_forever acquire");
    write_json_marker(
        &ready,
        &json!({
            "pid": std::process::id(),
            "lease_id": lease.lease_id(),
            "owner": lease.owner(),
            "path": lease.path(),
        }),
    );
    // Keep the guard alive without unwinding or dropping it; the parent kills
    // this process so no Rust destructor runs.
    loop {
        thread::sleep(Duration::from_secs(1));
    }
}

fn helper_race(args: &Value) {
    let dir = PathBuf::from(args["dir"].as_str().expect("dir"));
    let barrier = PathBuf::from(args["barrier"].as_str().expect("barrier"));
    let release = PathBuf::from(args["release"].as_str().expect("release"));
    let result = PathBuf::from(args["result"].as_str().expect("result"));
    assert!(
        wait_for_file(&barrier, Duration::from_secs(20)),
        "helper race timed out waiting for barrier"
    );
    match WorkspaceLease::try_acquire(&dir) {
        Ok(lease) => {
            write_json_marker(
                &result,
                &json!({
                    "status": "acquired",
                    "pid": std::process::id(),
                    "lease_id": lease.lease_id(),
                    "holder": lease.owner(),
                }),
            );
            assert!(
                wait_for_file(&release, Duration::from_secs(20)),
                "winner timed out waiting for release"
            );
            drop(lease);
        }
        Err(error) => {
            write_json_marker(
                &result,
                &json!({
                    "status": if error.is_busy() { "busy" } else { "error" },
                    "code": error.code(),
                    "message": error.to_string(),
                }),
            );
        }
    }
}

fn helper_commit(args: &Value) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("helper runtime");
    runtime.block_on(async move {
        let data_dir = PathBuf::from(args["data_dir"].as_str().expect("data_dir"));
        let project_id: Uuid = args["project_id"]
            .as_str()
            .expect("project_id")
            .parse()
            .expect("project id uuid");
        let request_id = args["request_id"].as_str().expect("request_id").to_string();
        let expected_parent = match &args["expected_parent"] {
            Value::Null => None,
            Value::String(text) => Some(text.parse::<Uuid>().expect("parent uuid")),
            other => panic!("bad expected_parent {other}"),
        };
        let content = args["content"].clone();
        let revision_id: Uuid = args["revision_id"]
            .as_str()
            .expect("revision_id")
            .parse()
            .expect("revision uuid");
        let silent = args["silent"].as_bool().unwrap_or(false);
        let result = PathBuf::from(args["result"].as_str().expect("result"));

        let store = match Store::open(&data_dir) {
            Ok(store) => store,
            Err(error) => {
                write_json_marker(
                    &result,
                    &json!({"status": "store_error", "message": format!("{error:#}")}),
                );
                return;
            }
        };
        let workspace = store.get(project_id).await.expect("workspace");
        let lease = match WorkspaceLease::try_acquire(&workspace.dir) {
            Ok(lease) => lease,
            Err(error) => {
                write_json_marker(
                    &result,
                    &json!({"status": "lease_error", "code": error.code(), "message": error.to_string()}),
                );
                return;
            }
        };
        let request = CommitRequest::new(request_id, expected_parent, content);
        let outcome = cutline::session::commit_revision(&workspace, request, move |project| {
            Ok(Revision {
                id: revision_id,
                number: project.revisions.len() + 1,
                parent: expected_parent,
                actor: "helper".into(),
                turn_id: Uuid::new_v4(),
                clips: vec![],
                rate: Rate { num: 25, den: 1 },
                width: 1920,
                height: 1080,
                frames: 25,
                focus_frame: 0,
                mix: Default::default(),
                overlays: vec![],
                captions: vec![],
            })
        })
        .await;
        if silent && outcome.is_ok() {
            // Simulate a committed mutation whose response is lost because the
            // process dies immediately, without running destructors.
            std::process::exit(0);
        }
        let payload = match outcome {
            Ok(outcome) => json!({
                "status": "ok",
                "revision_id": outcome.revision_id.to_string(),
                "revision_number": outcome.revision_number,
                "replayed": outcome.replayed,
            }),
            Err(error) => json!({
                "status": "error",
                "code": error.code(),
                "message": error.to_string(),
            }),
        };
        write_json_marker(&result, &payload);
        drop(lease);
        drop(workspace);
        drop(store);
    });
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn lease_is_exclusive_across_processes_and_releases_cleanly() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let other_workspace = temp.path().join("other-workspace");
    std::fs::create_dir_all(&other_workspace).expect("other workspace");

    let ready = temp.path().join("ready.json");
    let release = temp.path().join("release");
    let released = temp.path().join("released");
    let child = spawn_helper(
        "hold",
        &json!({
            "dir": workspace,
            "ready": ready,
            "release": release,
            "released": released,
        }),
    );
    let child_pid = child.id();
    assert!(
        wait_for_file(&ready, Duration::from_secs(20)),
        "holder helper did not become ready"
    );
    let ready_info = wait_for_json(&ready, Duration::from_secs(2));
    assert_eq!(ready_info["pid"].as_u64(), Some(u64::from(child_pid)));
    let child_lease_id = ready_info["lease_id"].as_str().expect("lease id").to_string();
    let lease_path = WorkspaceLease::lease_path(&workspace);
    let owner_path = WorkspaceLease::owner_record_path(&workspace);
    assert_eq!(
        ready_info["path"].as_str(),
        Some(lease_path.to_string_lossy().as_ref())
    );
    assert!(lease_path.starts_with(&workspace));
    assert!(owner_path.starts_with(&workspace));

    // Contender in parent process is rejected with holder metadata and the
    // holder's lease/owner records are not modified or truncated.
    let bytes_before = std::fs::read(&owner_path).expect("read held owner record");
    #[cfg(unix)]
    let lease_bytes_before = std::fs::read(&lease_path).expect("read held lease file");
    // On Windows LockFileEx blocks reads even on an empty file. The owner
    // record lives only in the sidecar, so the lock file must stay empty.
    #[cfg(windows)]
    assert_eq!(std::fs::metadata(&lease_path).unwrap().len(), 0);
    let busy = WorkspaceLease::try_acquire(&workspace).expect_err("holder must block parent");
    assert!(busy.is_busy(), "unexpected error: {busy}");
    assert_eq!(busy.code(), "busy");
    let holder = busy.holder().expect("holder metadata");
    assert_eq!(holder.pid(), child_pid);
    assert_eq!(holder.lease_id(), child_lease_id);
    assert_eq!(
        std::fs::read(&owner_path).expect("re-read held owner record"),
        bytes_before,
        "failed acquisition must preserve holder content"
    );
    #[cfg(unix)]
    assert_eq!(
        std::fs::read(&lease_path).expect("re-read held lease file"),
        lease_bytes_before,
        "failed acquisition must preserve lease file bytes"
    );
    #[cfg(windows)]
    assert_eq!(std::fs::metadata(&lease_path).unwrap().len(), 0);
    assert!(matches!(
        WorkspaceLease::acquire_timeout(&workspace, Duration::from_millis(40)),
        Err(cutline::session::lease::LeaseError::Busy { .. })
    ));

    // A different workspace directory is independent and not blocked.
    let other_lease = WorkspaceLease::try_acquire(&other_workspace).expect("other workspace lease");
    assert_eq!(other_lease.pid(), std::process::id());
    drop(other_lease);
    let busy_again = WorkspaceLease::try_acquire(&workspace).expect_err("still held by child");
    assert!(busy_again.is_busy());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let lease_dir_mode = std::fs::symlink_metadata(workspace.join(LEASE_DIR))
            .expect(".cutline metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(lease_dir_mode, 0o700, "lease directory must be owner-only");
        let lease_mode = std::fs::symlink_metadata(&lease_path)
            .expect("lease metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(lease_mode, 0o600, "lease file must be owner-only");
        let owner_mode = std::fs::symlink_metadata(&owner_path)
            .expect("owner sidecar metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(owner_mode, 0o600, "owner sidecar must be owner-only");
        assert!(!std::fs::symlink_metadata(workspace.join(LEASE_DIR))
            .expect(".cutline metadata")
            .file_type()
            .is_symlink());
    }

    // Graceful release: child drops its guard and exits.
    write_marker(&release, b"go");
    assert!(
        wait_for_file(&released, Duration::from_secs(20)),
        "holder helper did not release"
    );
    finish_child(child, "hold");
    assert!(lease_path.is_file(), "released lease file must remain in place");
    assert!(owner_path.is_file(), "released owner sidecar must remain in place");
    assert_eq!(
        std::fs::read(&owner_path).expect("read cleared owner sidecar").len(),
        0,
        "released owner sidecar is cleared"
    );

    // Parent can immediately acquire after the holder released. The release
    // did not unlink the lease file, so the parent's record is authoritative.
    let parent_lease = WorkspaceLease::try_acquire(&workspace).expect("acquire after release");
    assert_eq!(parent_lease.pid(), std::process::id());
    assert_ne!(parent_lease.lease_id(), child_lease_id);
    assert_eq!(parent_lease.owner_record(), owner_path.as_path());
    let parent_record: Value =
        serde_json::from_slice(&std::fs::read(&owner_path).expect("read parent owner record"))
            .expect("parse parent owner record");
    assert_eq!(parent_record["pid"].as_u64(), Some(u64::from(std::process::id())));
    assert_eq!(
        parent_record["lease_id"].as_str(),
        Some(parent_lease.lease_id())
    );
    #[cfg(unix)]
    {
        let mirror: Value =
            serde_json::from_slice(&std::fs::read(&lease_path).expect("read parent lease file"))
                .expect("parse mirror lease record");
        assert_eq!(mirror, parent_record);
    }
    assert!(lease_path.is_file());
    assert!(owner_path.is_file());
    drop(parent_lease);
    assert!(lease_path.is_file(), "drop must not unlink lease file");
    assert!(owner_path.is_file(), "drop must not unlink owner sidecar");
    assert_eq!(
        std::fs::read(&owner_path).expect("read cleared owner sidecar").len(),
        0,
        "drop clears owner metadata"
    );
    assert_eq!(
        std::fs::read(&lease_path).expect("read cleared lease file").len(),
        0,
        "released lock file must be empty"
    );
    let again = WorkspaceLease::try_acquire(&workspace).expect("reacquire after parent drop");
    drop(again);
    println!(
        "[lease-normal] holder pid={child_pid} lease_id={child_lease_id}; parent Busy kept holder record unchanged; release->parent acquired pid={} and file stayed in place",
        std::process::id()
    );
}

#[test]
fn release_never_truncates_hardlinked_sidecar_victim() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let lease = WorkspaceLease::try_acquire(&workspace).expect("acquire");
    let owner_path = WorkspaceLease::owner_record_path(&workspace);
    let victim = temp.path().join("victim.txt");
    std::fs::write(&victim, b"victim-content").expect("victim file");

    // Simulate an attacker swapping the diagnostic sidecar for a hard link to
    // a victim file while the lease is held.
    std::fs::remove_file(&owner_path).expect("remove sidecar while held");
    std::fs::hard_link(&victim, &owner_path).expect("hardlink sidecar to victim");

    drop(lease);
    assert_eq!(
        std::fs::read(&victim).expect("victim intact after release"),
        b"victim-content"
    );
    assert!(owner_path.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            std::fs::symlink_metadata(&owner_path)
                .expect("sidecar metadata")
                .nlink(),
            2,
            "Unix release refuses to truncate a multi-link sidecar"
        );
        assert_eq!(
            std::fs::read(&owner_path).expect("sidecar content"),
            b"victim-content"
        );
        std::fs::remove_file(&owner_path).expect("remove attacker hardlink");
    }
    #[cfg(not(unix))]
    {
        assert_eq!(
            std::fs::read(&owner_path).expect("replaced empty sidecar").len(),
            0,
            "non-Unix release atomically replaces the hard-linked entry with an empty file"
        );
    }
    let reacquired = WorkspaceLease::try_acquire(&workspace).expect("reacquire after release");
    assert_eq!(reacquired.pid(), std::process::id());
    drop(reacquired);
    assert_eq!(
        std::fs::read(&victim).expect("victim still intact after reacquire/drop"),
        b"victim-content"
    );
    println!("[lease-hardlink] hard-linked sidecar release left victim untouched");
}

#[test]
fn killed_holder_does_not_leave_a_deadlock() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let ready = temp.path().join("ready.json");
    let child = spawn_helper(
        "hold_forever",
        &json!({"dir": workspace, "ready": ready}),
    );
    let child_pid = child.id();
    assert!(
        wait_for_file(&ready, Duration::from_secs(20)),
        "holder helper did not become ready"
    );
    let info = wait_for_json(&ready, Duration::from_secs(2));
    let child_lease_id = info["lease_id"].as_str().expect("lease id").to_string();
    let lease_path = WorkspaceLease::lease_path(&workspace);
    let owner_path = WorkspaceLease::owner_record_path(&workspace);
    let stale_bytes = std::fs::read(&owner_path).expect("read held owner record");
    #[cfg(unix)]
    let stale_lease_bytes = std::fs::read(&lease_path).expect("read held lease file");
    #[cfg(windows)]
    assert_eq!(std::fs::metadata(&lease_path).unwrap().len(), 0);
    assert_eq!(info["pid"].as_u64(), Some(u64::from(child_pid)));
    let busy = WorkspaceLease::try_acquire(&workspace).expect_err("must be busy before kill");
    assert_eq!(busy.holder().map(|owner| owner.pid()), Some(child_pid));

    // SIGKILL on Unix / TerminateProcess on Windows: no destructor runs.
    let status = kill_child(child, "hold_forever");
    assert!(!status.success(), "killed helper must not exit successfully");
    assert_eq!(
        std::fs::read(&owner_path).expect("stale owner bytes"),
        stale_bytes,
        "kill leaves stale owner metadata behind"
    );
    #[cfg(unix)]
    assert_eq!(
        std::fs::read(&lease_path).expect("stale lease bytes"),
        stale_lease_bytes,
        "kill leaves lease file bytes unchanged"
    );
    #[cfg(windows)]
    assert!(std::fs::read(&lease_path).unwrap().is_empty());

    // The OS released the advisory lock even though the stale PID text and
    // JSON record remain on disk; the next process acquires immediately and
    // overwrites the stale record.
    let acquired = WorkspaceLease::try_acquire(&workspace).expect("acquire after holder killed");
    assert_eq!(acquired.pid(), std::process::id());
    assert_ne!(acquired.lease_id(), child_lease_id);
    assert_eq!(acquired.owner_record(), owner_path.as_path());
    let record: Value =
        serde_json::from_slice(&std::fs::read(&owner_path).expect("new owner record"))
            .expect("parse new owner record");
    assert_eq!(record["pid"].as_u64(), Some(u64::from(std::process::id())));
    assert_eq!(record["lease_id"].as_str(), Some(acquired.lease_id()));
    assert!(lease_path.is_file());
    assert!(owner_path.is_file());
    println!(
        "[lease-kill] killed holder pid={child_pid} status={status:?}; stale record pid={} remained on disk; parent pid={} reacquired lease_id={}",
        info["pid"],
        std::process::id(),
        acquired.lease_id()
    );
}

#[test]
fn concurrent_processes_only_one_acquires_the_same_workspace() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let barrier = temp.path().join("barrier");
    let release = temp.path().join("release");
    let mut children = Vec::new();
    let mut results = Vec::new();
    for index in 0..5 {
        let result = temp.path().join(format!("result-{index}.json"));
        let child = spawn_helper(
            "race",
            &json!({
                "dir": workspace,
                "barrier": barrier,
                "release": release,
                "result": result,
            }),
        );
        children.push(child);
        results.push(result);
    }
    write_marker(&barrier, b"go");
    let parsed: Vec<Value> = results
        .iter()
        .map(|path| wait_for_json(path, Duration::from_secs(20)))
        .collect();
    let winners: Vec<&Value> = parsed
        .iter()
        .filter(|value| value["status"] == "acquired")
        .collect();
    let losers: Vec<&Value> = parsed
        .iter()
        .filter(|value| value["status"] == "busy")
        .collect();
    assert_eq!(winners.len(), 1, "exactly one process may acquire: {parsed:?}");
    assert_eq!(losers.len(), 4, "all other processes must report busy: {parsed:?}");
    let winner_pid = winners[0]["pid"].as_u64().expect("winner pid");
    let winner_lease_id = winners[0]["lease_id"].as_str().expect("winner lease id");
    let winner_index = parsed
        .iter()
        .position(|value| value["status"] == "acquired")
        .expect("winner index");
    assert_eq!(winner_pid, u64::from(children[winner_index].id()));

    // While the winner still holds the lease, the parent observes detailed
    // holder metadata for the winning process.
    let busy = WorkspaceLease::try_acquire(&workspace).expect_err("winner still holds");
    assert_eq!(busy.holder().map(|owner| u64::from(owner.pid())), Some(winner_pid));
    assert_eq!(
        busy.holder().map(|owner| owner.lease_id()),
        Some(winner_lease_id)
    );

    write_marker(&release, b"go");
    for (index, child) in children.into_iter().enumerate() {
        finish_child(child, &format!("race-{index}"));
    }
    let parent = WorkspaceLease::try_acquire(&workspace).expect("acquire after winner exits");
    assert_eq!(parent.pid(), std::process::id());
    assert_eq!(parent.lease_id().len(), 36);
    println!(
        "[lease-race] 5 children raced; winner pid={winner_pid} lease_id={winner_lease_id}; losers busy=4; parent acquired after winner exit pid={}",
        parent.pid()
    );
}

#[test]
fn unsafe_lease_paths_are_rejected_without_touching_existing_files() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let victim_dir = temp.path().join("victim");
    std::fs::create_dir_all(&victim_dir).expect("victim dir");
    let victim_file = victim_dir.join("keep.txt");
    std::fs::write(&victim_file, b"do-not-touch").expect("victim file");

    // A workspace whose `.cutline` entry is a file is rejected.
    std::fs::write(workspace.join(LEASE_DIR), b"occupied").expect("blocking file");
    let error = WorkspaceLease::try_acquire(&workspace).expect_err("file in place of .cutline");
    assert!(!error.is_busy());
    assert_eq!(error.code(), "io_error");
    assert_eq!(
        std::fs::read(workspace.join(LEASE_DIR)).expect("blocking file preserved"),
        b"occupied"
    );
    std::fs::remove_file(workspace.join(LEASE_DIR)).expect("remove blocking file");

    #[cfg(windows)]
    {
        std::fs::create_dir(workspace.join(LEASE_DIR)).unwrap();
        for entry in [
            WorkspaceLease::lease_path(&workspace),
            WorkspaceLease::owner_record_path(&workspace),
        ] {
            std::fs::hard_link(&victim_file, &entry).unwrap();
            let error = WorkspaceLease::try_acquire(&workspace).expect_err("hardlink lease entry");
            assert!(!error.is_busy());
            assert_eq!(std::fs::read(&victim_file).unwrap(), b"do-not-touch");
            assert_eq!(std::fs::read(&entry).unwrap(), b"do-not-touch");
            std::fs::remove_file(entry).unwrap();
        }
        WorkspaceLease::try_acquire(&workspace).expect("reacquire after rejected hard links");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

        // `.cutline` itself is a symlink to another directory: refused.
        symlink(&victim_dir, workspace.join(LEASE_DIR)).expect("symlink .cutline");
        let error = WorkspaceLease::try_acquire(&workspace).expect_err("symlink .cutline");
        assert!(!error.is_busy());
        assert!(std::fs::symlink_metadata(workspace.join(LEASE_DIR))
            .expect("cutline link")
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&victim_file).expect("victim intact"), b"do-not-touch");
        assert!(!victim_dir.join("workspace.lease").exists());
        std::fs::remove_file(workspace.join(LEASE_DIR)).expect("unlink .cutline symlink");

        // Lease file is a symlink to a victim file: refused, victim untouched.
        std::fs::create_dir(workspace.join(LEASE_DIR)).expect("real .cutline");
        symlink(&victim_file, workspace.join(LEASE_DIR).join("workspace.lease"))
            .expect("symlink lease file");
        let error = WorkspaceLease::try_acquire(&workspace).expect_err("symlink lease file");
        assert!(!error.is_busy());
        assert!(std::fs::symlink_metadata(workspace.join(LEASE_DIR).join("workspace.lease"))
            .expect("lease link")
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&victim_file).expect("victim intact"), b"do-not-touch");
        assert!(!victim_dir.join("workspace.lease").exists());
        assert!(!victim_dir.join("workspace.lease.owner").exists());
        std::fs::remove_file(workspace.join(LEASE_DIR).join("workspace.lease"))
            .expect("unlink lease symlink");

        // Owner sidecar symlink/hard link: refused after acquiring the lock,
        // victim/hard-link source untouched and no holder record published.
        let owner_link = workspace.join(LEASE_DIR).join("workspace.lease.owner");
        symlink(&victim_file, &owner_link).expect("symlink owner sidecar");
        let error = WorkspaceLease::try_acquire(&workspace).expect_err("symlink owner sidecar");
        assert!(!error.is_busy());
        assert_eq!(error.code(), "io_error");
        assert!(std::fs::symlink_metadata(&owner_link)
            .expect("owner link")
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&victim_file).expect("victim intact"), b"do-not-touch");
        std::fs::remove_file(&owner_link).expect("unlink owner sidecar symlink");

        let hardlink_source = temp.path().join("owner-hardlink-source.txt");
        std::fs::write(&hardlink_source, b"owner-source").expect("hardlink source");
        std::fs::hard_link(&hardlink_source, &owner_link).expect("hard link owner sidecar");
        let error = WorkspaceLease::try_acquire(&workspace).expect_err("hardlink owner sidecar");
        assert!(!error.is_busy());
        assert_eq!(error.code(), "io_error");
        assert_eq!(
            std::fs::read(&hardlink_source).expect("hardlink source intact"),
            b"owner-source"
        );
        assert_eq!(std::fs::symlink_metadata(&owner_link).expect("hardlink metadata").nlink(), 2);
        std::fs::remove_file(&owner_link).expect("unlink owner sidecar hardlink");
        assert!(!victim_dir.join("workspace.lease.owner").exists());

        // Existing permissive directory/file modes are tightened to 0700/0600.
        std::fs::set_permissions(workspace.join(LEASE_DIR), std::fs::Permissions::from_mode(0o755))
            .expect("loosen .cutline");
        let lease_file = workspace.join(LEASE_DIR).join("workspace.lease");
        std::fs::write(&lease_file, b"stale unowned record").expect("precreate lease file");
        std::fs::set_permissions(&lease_file, std::fs::Permissions::from_mode(0o644))
            .expect("loosen lease file");
        let lease = WorkspaceLease::try_acquire(&workspace).expect("tighten and acquire");
        assert_eq!(
            std::fs::symlink_metadata(workspace.join(LEASE_DIR))
                .expect(".cutline metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::symlink_metadata(&lease_file)
                .expect("lease metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::symlink_metadata(&owner_link)
                .expect("owner sidecar metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(lease.path(), lease_file.as_path());
        assert_eq!(lease.owner_record(), owner_link.as_path());
        drop(lease);
    }
}

#[cfg(unix)]
#[test]
fn unix_read_only_lease_file_is_tightened_before_acquisition() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let lease_dir = workspace.join(LEASE_DIR);
    std::fs::create_dir(&lease_dir).expect(".cutline");
    std::fs::set_permissions(&lease_dir, std::fs::Permissions::from_mode(0o700))
        .expect(".cutline mode");
    let lease_file = lease_dir.join("workspace.lease");
    let owner_file = lease_dir.join("workspace.lease.owner");

    for mode in [0o400, 0o444, 0o000] {
        std::fs::write(&lease_file, b"stale-unlocked-record").expect("seed lease file");
        std::fs::set_permissions(&lease_file, std::fs::Permissions::from_mode(mode))
            .expect("set restrictive lease mode");
        let lease = WorkspaceLease::try_acquire(&workspace)
            .unwrap_or_else(|error| panic!("mode {mode:04o} acquire failed: {error}"));
        assert_eq!(lease.pid(), std::process::id());
        assert_eq!(
            std::fs::symlink_metadata(&lease_file)
                .expect("lease metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "lease file mode {mode:04o} must tighten to 0600"
        );
        assert_eq!(
            std::fs::symlink_metadata(&owner_file)
                .expect("owner metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let record: Value =
            serde_json::from_slice(&std::fs::read(&owner_file).expect("owner record"))
                .expect("parse owner record");
        assert_eq!(record["lease_id"].as_str(), Some(lease.lease_id()));
        let mirror: Value =
            serde_json::from_slice(&std::fs::read(&lease_file).expect("lease record"))
                .expect("parse lease record");
        assert_eq!(mirror, record, "Unix mirror must match the owner sidecar");
        drop(lease);
        assert_eq!(
            std::fs::read(&lease_file).expect("cleared lease").len(),
            0,
            "drop clears the lease file"
        );
        assert_eq!(
            std::fs::read(&owner_file).expect("cleared owner").len(),
            0,
            "drop clears the owner sidecar"
        );
    }
}

#[tokio::test]
async fn cross_process_lost_response_and_crash_replay_commit_once() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("data");
    let project_id = {
        let store = Store::open(&data_dir).expect("open store");
        let created = store.create("跨进程提交".into()).await.expect("create project");
        drop(store);
        created.id
    };
    let workspace_dir = data_dir
        .join("projects")
        .join(project_id.to_string());
    let result_path = temp.path().join("result.json");
    let v1_id = Uuid::new_v4();
    let content_v1 = json!({"edit": "v1", "value": 1});

    // Process A commits successfully and exits immediately without returning a
    // response (no destructors, no result file): a lost response.
    let args_a = commit_args(
        &data_dir,
        project_id,
        "lost-req",
        None,
        &content_v1,
        v1_id,
        true,
        &result_path,
    );
    let child_a = spawn_helper("commit", &args_a);
    let pid_a = child_a.id();
    finish_child(child_a, "silent-commit-a");
    assert!(!result_path.exists(), "silent helper must not write a result");
    let disk_after_a: Value = serde_json::from_slice(
        &std::fs::read(workspace_dir.join("project.json")).expect("read project.json after A"),
    )
    .expect("parse project.json");
    assert_eq!(disk_after_a["revisions"].as_array().map(Vec::len), Some(1));
    assert_eq!(disk_after_a["current"].as_str(), Some(v1_id.to_string().as_str()));
    assert_eq!(disk_after_a["revisions"][0]["id"].as_str(), Some(v1_id.to_string().as_str()));
    // A bypassed Drop, so its lease record is still on disk but the OS lock is
    // gone and B can take over.
    let owner_path = WorkspaceLease::owner_record_path(&workspace_dir);
    let lease_record: Value = serde_json::from_slice(
        &std::fs::read(&owner_path).expect("read stale owner record"),
    )
    .expect("parse stale owner record");
    assert_eq!(lease_record["pid"].as_u64(), Some(u64::from(pid_a)));

    // Process B retries the same request_id + canonical-equal content (key
    // order differs). It must replay A's outcome and not add a revision.
    let replacement_id = Uuid::new_v4();
    let args_b = commit_args(
        &data_dir,
        project_id,
        "lost-req",
        None,
        &json!({"value": 1, "edit": "v1"}),
        replacement_id,
        false,
        &result_path,
    );
    finish_child(spawn_helper("commit", &args_b), "replay-commit-b");
    let result_b = wait_for_json(&result_path, Duration::from_secs(5));
    assert_eq!(result_b["status"], "ok", "result B: {result_b}");
    assert_eq!(result_b["replayed"], true);
    assert_eq!(result_b["revision_id"].as_str(), Some(v1_id.to_string().as_str()));
    assert_eq!(result_b["revision_number"], 1);
    assert_ne!(replacement_id, v1_id, "planner must not have used B's revision id");
    let disk_after_b: Value = serde_json::from_slice(
        &std::fs::read(workspace_dir.join("project.json")).expect("read project.json after B"),
    )
    .expect("parse project.json");
    assert_eq!(disk_after_b["revisions"].as_array().map(Vec::len), Some(1));
    assert_eq!(disk_after_b["current"].as_str(), Some(v1_id.to_string().as_str()));

    // Same request_id with different content in a third process is rejected.
    std::fs::remove_file(&result_path).expect("clear result file");
    let args_c = commit_args(
        &data_dir,
        project_id,
        "lost-req",
        None,
        &json!({"edit": "v2", "value": 2}),
        Uuid::new_v4(),
        false,
        &result_path,
    );
    finish_child(spawn_helper("commit", &args_c), "conflict-commit-c");
    let result_c = wait_for_json(&result_path, Duration::from_secs(5));
    assert_eq!(result_c["status"], "error", "result C: {result_c}");
    assert_eq!(result_c["code"], "request_conflict");
    let disk_after_c: Value = serde_json::from_slice(
        &std::fs::read(workspace_dir.join("project.json")).expect("read project.json after C"),
    )
    .expect("parse project.json");
    assert_eq!(disk_after_c["revisions"].as_array().map(Vec::len), Some(1));

    // Simulate a crash after project commit but before the dedup index write:
    // remove commits.json and let another process replay from the journal.
    let index_path = workspace_dir.join(COMMIT_LEDGER_FILE);
    std::fs::remove_file(&index_path).expect("remove commit index");
    assert!(!index_path.exists());
    std::fs::remove_file(&result_path).expect("clear result file");
    let args_d = commit_args(
        &data_dir,
        project_id,
        "lost-req",
        None,
        &content_v1,
        Uuid::new_v4(),
        false,
        &result_path,
    );
    finish_child(spawn_helper("commit", &args_d), "journal-replay-commit-d");
    let result_d = wait_for_json(&result_path, Duration::from_secs(5));
    assert_eq!(result_d["status"], "ok", "result D: {result_d}");
    assert_eq!(result_d["replayed"], true);
    assert_eq!(result_d["revision_id"].as_str(), Some(v1_id.to_string().as_str()));
    assert_eq!(result_d["revision_number"], 1);
    assert!(index_path.is_file(), "index is rebuilt from the durable journal");
    let disk_after_d: Value = serde_json::from_slice(
        &std::fs::read(workspace_dir.join("project.json")).expect("read project.json after D"),
    )
    .expect("parse project.json");
    assert_eq!(disk_after_d["revisions"].as_array().map(Vec::len), Some(1));

    // A different request_id based on the stale same parent fails with
    // parent_conflict in another process.
    std::fs::remove_file(&result_path).expect("clear result file");
    let args_e = commit_args(
        &data_dir,
        project_id,
        "stale-other-req",
        None,
        &json!({"edit": "other"}),
        Uuid::new_v4(),
        false,
        &result_path,
    );
    finish_child(spawn_helper("commit", &args_e), "stale-parent-commit-e");
    let result_e = wait_for_json(&result_path, Duration::from_secs(5));
    assert_eq!(result_e["status"], "error", "result E: {result_e}");
    assert_eq!(result_e["code"], "parent_conflict");

    // A new request against the current revision commits v2 in another process.
    std::fs::remove_file(&result_path).expect("clear result file");
    let v2_id = Uuid::new_v4();
    let args_f = commit_args(
        &data_dir,
        project_id,
        "next-req",
        Some(v1_id),
        &json!({"edit": "v2"}),
        v2_id,
        false,
        &result_path,
    );
    finish_child(spawn_helper("commit", &args_f), "next-commit-f");
    let result_f = wait_for_json(&result_path, Duration::from_secs(5));
    assert_eq!(result_f["status"], "ok", "result F: {result_f}");
    assert_eq!(result_f["replayed"], false);
    assert_eq!(result_f["revision_id"].as_str(), Some(v2_id.to_string().as_str()));
    assert_eq!(result_f["revision_number"], 2);

    let store = Store::open(&data_dir).expect("reopen store");
    let workspace = store.get(project_id).await.expect("workspace");
    let project = workspace.snapshot().await;
    assert_eq!(project.revisions.len(), 2);
    assert_eq!(project.current, Some(v2_id));
    assert_eq!(project.revisions[0].id, v1_id);
    assert_eq!(project.revisions[1].id, v2_id);
    let _: Project = project;
    println!(
        "[lease-commit] silent pid={pid_a} committed revision={v1_id}; B replayed=true revision={}; C request_conflict; journal-only replay D replayed=true; E parent_conflict; F committed revision={v2_id}; final revisions=2",
        result_b["revision_id"],
    );
}
