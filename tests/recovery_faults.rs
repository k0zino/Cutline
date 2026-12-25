//! T26-B：回归检查与故障注入（第二步）。
//!
//! 在 T26-A 的损坏输入/成功路径回归之上补真正缺口，全部限定在独立临时目录
//! 与本二进制派生的子进程内，不使用网络、FFmpeg、真实剪辑软件或用户目录：
//! - 真实子进程持有 Store `.lock` 与 running 回合时被 SIGKILL，重开恢复；
//! - 真实子进程创建预览 staging 后被 SIGKILL：旧版本仍可读，活动任务不会被
//!   当成 Playable；产品没有自动崩溃回收，必须先显式 fail 再 retry，旧 staging
//!   需手动清理；
//! - 真实子进程在交付包 staging 复制中途被 SIGKILL；旧包保持、半成品不发布；
//!   T20-B 不会自动回收遗留 `.staging-delivery-*`，需手动清理；
//! - 真实子进程在 replace_existing 的 `AfterBackupMove` 被 SIGKILL：旧包仅在
//!   隐藏 `.backup-delivery-*` 中，目标缺失；手动恢复旧包后再发布成功；
//! - 快照建立后删除源文件：收集/发布结构化拒绝；恢复后成功；
//! - 收集后源文件被截断、替换为符号链接或同长度篡改：`SourceChanged` /
//!   `SourceNotRegular` 拒绝，旧交付保持且可重连；恢复源文件后发布成功。
//!
//! 平台：本文件在 macOS/Unix 上实际运行；Windows 的子进程 kill / 文件锁 /
//! rename 语义未实机验证（仅静态共用标准库 API）。最终三款剪辑软件的真机
//! 导入/重开不在本文件覆盖范围内。

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use cutline::{
    audio::Mix,
    export::{
        build_export_snapshot,
        delivery::{
            DeliveryCollectionPlan, DeliveryManifest, DeliveryUnresolvedReason,
            collect_delivery_plan, collect_delivery_plan_from_snapshot,
            reconnect_delivery_manifest,
        },
        package::{
            DELIVERY_BACKUP_PREFIX, DELIVERY_MANIFEST_FILENAME, DELIVERY_PUBLISH_REPORT_JSON,
            DELIVERY_STAGING_PREFIX, DeliveryPackageOptions, DeliveryPublishFailureKind,
            DeliveryPublishHook, InjectedPackageFailure, PackagePublishEvent,
            PackagePublishEventKind, publish_delivery_package, publish_delivery_package_with,
        },
        snapshot::{SnapshotDeliveryStatus, SnapshotSourceStatus},
    },
    preview_tasks::{PreviewTaskCoordinator, PreviewTaskOutcome, PreviewTaskState},
    project::{Asset, Clip, PreviewError, PreviewState, PreviewStatus, Revision, Status, Turn},
    session::{CommitRequest, commit_revision},
    store::{STORE_LOCKED_CONTEXT, Store, Workspace},
    time::Rate,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const HELPER_ENV: &str = "CUTLINE_T26B_HELPER";
const ARGS_ENV: &str = "CUTLINE_T26B_ARGS";
const HELPER_TEST: &str = "t26b_subprocess_helper";

// ---------------------------------------------------------------------------
// Shared parent-side helpers
// ---------------------------------------------------------------------------

fn write_marker(path: &Path, bytes: &[u8]) {
    let temporary = path.with_file_name(format!(".t26b-marker-{}", Uuid::new_v4().simple()));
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

fn kill_child(mut child: Child, label: &str) -> std::process::ExitStatus {
    assert!(
        child.try_wait().expect("poll helper before kill").is_none(),
        "helper {label} exited before it was killed"
    );
    child.kill().expect("kill helper");
    child.wait().expect("reap killed helper")
}

async fn begin_turn(workspace: &Workspace, text: &str) -> Turn {
    let turn = Turn::new(text.into(), None, None);
    workspace
        .begin(turn.clone(), CancellationToken::new())
        .await
        .expect("begin turn");
    turn
}

fn base_revision(number: usize, parent: Option<Uuid>, turn_id: Uuid, frames: i64) -> Revision {
    Revision {
        id: Uuid::new_v4(),
        number,
        parent,
        actor: "recovery-faults".into(),
        turn_id,
        clips: vec![],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames,
        focus_frame: 0,
        mix: Mix::default(),
        overlays: vec![],
        captions: vec![],
    }
}

fn stage_preview_files(
    workspace: &Workspace,
    prefix: &str,
    files: &[(&str, &[u8])],
) -> tempfile::TempDir {
    let revisions_dir = workspace.dir.join("revisions");
    fs::create_dir_all(&revisions_dir).expect("revisions dir");
    let staged = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(&revisions_dir)
        .expect("staged preview dir");
    for (name, bytes) in files {
        fs::write(staged.path().join(name), bytes).expect("write staged preview file");
    }
    staged
}

fn deterministic_bytes(seed: u8, size: usize) -> Vec<u8> {
    let mut state: u32 = 0x9e37_79b9 ^ u32::from(seed);
    let mut out = Vec::with_capacity(size);
    for _ in 0..size {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        out.push(((state >> 24) as u8) ^ seed);
    }
    out
}

fn snapshot_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, current: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let mut entries: Vec<_> = fs::read_dir(current)
            .unwrap_or_else(|error| panic!("read_dir {}: {error}", current.display()))
            .map(|entry| entry.expect("entry"))
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).expect("metadata");
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if metadata.file_type().is_symlink() {
                out.insert(format!("{relative}@symlink"), b"SYMLINK".to_vec());
            } else if metadata.is_dir() {
                walk(root, &path, out);
            } else {
                out.insert(relative, fs::read(&path).expect("read snapshot file"));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn entry_names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .expect("read directory")
        .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn transient_entries(directory: &Path) -> Vec<String> {
    entry_names(directory)
        .into_iter()
        .filter(|name| {
            name.starts_with(DELIVERY_STAGING_PREFIX) || name.starts_with(DELIVERY_BACKUP_PREFIX)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Ignored child-process entry point
// ---------------------------------------------------------------------------

#[test]
#[ignore]
fn t26b_subprocess_helper() {
    let Ok(mode) = std::env::var(HELPER_ENV) else {
        return;
    };
    let args: Value = serde_json::from_str(
        &std::env::var(ARGS_ENV).expect("helper args environment variable"),
    )
    .expect("helper args JSON");
    match mode.as_str() {
        "hold_store_running_turn" => helper_hold_store_running_turn(&args),
        "preview_stage_and_hold" => helper_preview_stage_and_hold(&args),
        "delivery_publish_pause" => helper_delivery_publish_pause(&args),
        other => panic!("unknown recovery helper mode {other}"),
    }
}

fn helper_hold_store_running_turn(args: &Value) {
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
        let ready = PathBuf::from(args["ready"].as_str().expect("ready"));
        let store = Store::open(&data_dir).expect("helper open store");
        let workspace = store.get(project_id).await.expect("helper workspace");
        let turn = Turn::new("helper-running-turn".into(), None, None);
        workspace
            .begin(turn.clone(), CancellationToken::new())
            .await
            .expect("helper begin running turn");
        write_json_marker(
            &ready,
            &json!({
                "pid": std::process::id(),
                "turn_id": turn.id.to_string(),
                "lock_path": data_dir.join(".lock"),
            }),
        );
        // Hold Store `_lock` and the persisted Running turn until SIGKILL; no
        // destructor or finish() runs in this child.
        let _hold = (store, workspace, turn);
        loop {
            thread::sleep(Duration::from_secs(1));
        }
    });
}

fn helper_preview_stage_and_hold(args: &Value) {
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
        let revision_id: Uuid = args["revision_id"]
            .as_str()
            .expect("revision_id")
            .parse()
            .expect("revision id uuid");
        let ready = PathBuf::from(args["ready"].as_str().expect("ready"));
        let store = Store::open(&data_dir).expect("helper open store");
        let workspace = store.get(project_id).await.expect("helper workspace");
        let coordinator = PreviewTaskCoordinator::new(workspace.clone());
        let task = coordinator.submit(revision_id).await.expect("helper submit");
        assert_eq!(
            coordinator.start(task.handle()).await.expect("helper start"),
            PreviewTaskOutcome::Applied
        );
        let revisions_dir = workspace.dir.join("revisions");
        fs::create_dir_all(&revisions_dir).expect("helper revisions dir");
        let staged = tempfile::Builder::new()
            .prefix(".recovery-preview-stage-")
            .tempdir_in(&revisions_dir)
            .expect("helper staged preview dir");
        fs::write(
            staged.path().join("preview.mp4"),
            b"partial-preview-bytes-from-killed-worker",
        )
        .expect("helper partial preview");
        write_json_marker(
            &ready,
            &json!({
                "pid": std::process::id(),
                "task_id": task.task_id.to_string(),
                "generation": task.generation,
                "staged_path": staged.path(),
            }),
        );
        // The worker is killed mid-preview: staging TempDir and task stay as-is.
        let _hold = (store, workspace, staged);
        loop {
            thread::sleep(Duration::from_secs(1));
        }
    });
}

fn helper_delivery_publish_pause(args: &Value) {
    let manifest: DeliveryManifest = serde_json::from_value(
        args["manifest"].clone(),
    )
    .expect("helper manifest");
    let mut sources = BTreeMap::new();
    for (key, value) in args["sources"].as_object().expect("sources") {
        sources.insert(
            key.clone(),
            PathBuf::from(value.as_str().expect("source path")),
        );
    }
    let plan = DeliveryCollectionPlan { manifest, sources };
    let target = PathBuf::from(args["target"].as_str().expect("target"));
    let replace_existing = args["replace_existing"].as_bool().unwrap_or(false);
    let pause_event = args["pause_event"]
        .as_str()
        .expect("pause_event")
        .to_string();
    let ready = PathBuf::from(args["ready"].as_str().expect("ready"));
    let paused = Arc::new(AtomicBool::new(false));
    let paused_for_hook = paused.clone();
    let ready_for_hook = ready.clone();
    let event_for_hook = pause_event.clone();
    let hook: Arc<dyn DeliveryPublishHook> = Arc::new(move |event: &PackagePublishEvent<'_>| {
        let should_pause = match event_for_hook.as_str() {
            "during_copy" => {
                event.kind == PackagePublishEventKind::DuringCopyFile
                    && event.bytes_written.unwrap_or(0) > 0
            }
            "after_backup_move" => event.kind == PackagePublishEventKind::AfterBackupMove,
            other => panic!("unknown pause event {other}"),
        };
        if should_pause && !paused_for_hook.swap(true, Ordering::SeqCst) {
            write_json_marker(
                &ready_for_hook,
                &json!({
                    "pid": std::process::id(),
                    "event": event_for_hook.clone(),
                    "staging_dir": event.staging_dir.map(|path| path.to_path_buf()),
                    "relative_path": event.relative_path,
                    "entry_id": event.entry_id,
                    "bytes_written": event.bytes_written,
                    "total_bytes": event.total_bytes,
                }),
            );
            // Block until parent kills this process; no Drop cleanup runs.
            loop {
                thread::sleep(Duration::from_secs(1));
            }
        }
        Ok::<(), InjectedPackageFailure>(())
    });
    let options = DeliveryPackageOptions::new()
        .with_replace_existing(replace_existing)
        .with_hook(hook);
    let outcome = publish_delivery_package_with(&plan, &target, options);
    let diagnostic = match outcome {
        Ok(published) => json!({"status": "ok", "published": published.report.published}),
        Err(error) => json!({
            "status": "error",
            "code": error.code(),
            "message": error.to_string(),
        }),
    };
    write_json_marker(
        &ready.with_file_name("t26b-unexpected-result.json"),
        &diagnostic,
    );
    std::process::exit(2);
}

// ---------------------------------------------------------------------------
// Scenario 1: process killed while holding Store lock + running turn
// ---------------------------------------------------------------------------

#[tokio::test]
async fn t26b_killed_store_process_releases_lock_and_recovers_running_turn() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("data");
    let project_id = {
        let store = Store::open(&data_dir).expect("open store");
        let created = store
            .create("T26B 存储锁与运行回合".into())
            .await
            .expect("create project");
        created.id
    };

    let ready = temp.path().join("store-ready.json");
    let child = spawn_helper(
        "hold_store_running_turn",
        &json!({
            "data_dir": data_dir,
            "project_id": project_id.to_string(),
            "ready": ready,
        }),
    );
    let child_pid = child.id();
    assert!(
        wait_for_file(&ready, Duration::from_secs(20)),
        "store helper did not become ready"
    );
    let info = wait_for_json(&ready, Duration::from_secs(2));
    assert_eq!(info["pid"].as_u64(), Some(u64::from(child_pid)));
    let turn_id: Uuid = info["turn_id"]
        .as_str()
        .expect("turn id")
        .parse()
        .expect("turn uuid");
    assert!(
        data_dir.join(".lock").is_file(),
        "child Store must hold .lock file"
    );

    // While the child is alive, another process cannot open the same Store.
    let blocked = match Store::open(&data_dir) {
        Ok(_) => panic!("child holds Store .lock"),
        Err(error) => error,
    };
    assert!(
        format!("{blocked:#}").contains(STORE_LOCKED_CONTEXT),
        "unexpected blocked error: {blocked:#}"
    );

    // SIGKILL on Unix / TerminateProcess on Windows: no destructor runs.
    let status = kill_child(child, "store lock helper");
    assert!(!status.success(), "killed helper must not exit successfully");
    assert!(
        data_dir.join(".lock").is_file(),
        ".lock file remains on disk after kill; OS lock is what was released"
    );

    // A fresh Store opens immediately and repairs the interrupted running turn.
    let store = Store::open(&data_dir).expect("reopen store after SIGKILL");
    let workspace = store.get(project_id).await.expect("workspace after reopen");
    let snapshot = workspace.snapshot().await;
    assert_eq!(snapshot.revisions.len(), 0);
    assert_eq!(snapshot.current, None);
    let recovered_turn = snapshot.turns.last().expect("persisted turn");
    assert_eq!(recovered_turn.id, turn_id);
    assert!(recovered_turn.status == Status::Stopped);
    assert_eq!(
        recovered_turn.notice.as_deref(),
        Some("上次运行已中断，可以继续发送消息。")
    );

    // Recovered workspace accepts a normal continuation commit without duplicates.
    let next_turn = begin_turn(&workspace, "恢复后继续").await;
    let v1 = base_revision(1, None, next_turn.id, 25);
    let v1_id = v1.id;
    let outcome = commit_revision(
        &workspace,
        CommitRequest::new("t26b-after-store-kill", None, json!({"op": "recover"})),
        |project| {
            assert_eq!(project.current, None);
            Ok(v1.clone())
        },
    )
    .await
    .expect("commit after recovery");
    workspace.finish(next_turn.id, Status::Done, None).await;
    assert_eq!(outcome.revision_id, v1_id);
    assert_eq!(outcome.revision_number, 1);
    assert!(!outcome.replayed);

    let replay = commit_revision(
        &workspace,
        CommitRequest::new("t26b-after-store-kill", None, json!({"op": "recover"})),
        |_| panic!("replay after reopen must not run planner"),
    )
    .await
    .expect("replay after reopen");
    assert!(replay.replayed);
    assert_eq!(replay.revision_id, v1_id);
    assert_eq!(replay.revision_number, 1);

    drop(workspace);
    drop(store);
    let store = Store::open(&data_dir).expect("second reopen");
    let workspace = store.get(project_id).await.expect("workspace second reopen");
    let final_snapshot = workspace.snapshot().await;
    assert_eq!(final_snapshot.revisions.len(), 1, "no duplicate or half version");
    assert_eq!(final_snapshot.current, Some(v1_id));
    assert_eq!(final_snapshot.turns.len(), 2);
    assert!(final_snapshot.turns[0].status == Status::Stopped);
    assert!(final_snapshot.turns[1].status == Status::Done);

    println!(
        "[t26b-store-kill] pid={child_pid} held Store .lock + Running turn; parent blocked with STORE_LOCKED_CONTEXT; SIGKILL released OS lock; reopen turned turn {turn_id} into Stopped; continuation committed revision {v1_id} once and replay replayed"
    );
}

// ---------------------------------------------------------------------------
// Scenario 2: preview worker SIGKILL mid-staging
// ---------------------------------------------------------------------------

#[tokio::test]
async fn t26b_killed_preview_worker_preserves_old_version_and_requires_manual_fail_then_retry() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("data");
    let (project_id, v1_id, v2_id, v1_bytes) = {
        let store = Store::open(&data_dir).expect("open store");
        let created = store
            .create("T26B 预览进程崩溃".into())
            .await
            .expect("create project");
        let workspace = store.get(created.id).await.expect("workspace");

        let t1 = begin_turn(&workspace, "保存可播放 v1").await;
        let v1 = base_revision(1, None, t1.id, 75);
        let v1_id = v1.id;
        let staged_v1 = stage_preview_files(
            &workspace,
            ".recovery-v1-",
            &[("preview.mp4", b"v1-good-movie"), ("poster.jpg", b"v1-poster")],
        );
        workspace
            .publish(v1, staged_v1)
            .await
            .expect("publish playable v1");
        workspace.finish(t1.id, Status::Done, None).await;
        let v1_bytes = fs::read(workspace.revision_dir(v1_id).join("preview.mp4"))
            .expect("read v1 preview");

        let t2 = begin_turn(&workspace, "保存无预览 v2").await;
        let v2 = base_revision(2, Some(v1_id), t2.id, 50);
        let v2_id = v2.id;
        workspace
            .save_revision_only(v2)
            .await
            .expect("save v2 without preview");
        workspace.finish(t2.id, Status::Done, None).await;
        assert_eq!(
            workspace.preview_status(v1_id).await.expect("v1 status"),
            PreviewStatus::playable()
        );
        assert_eq!(
            workspace.preview_status(v2_id).await.expect("v2 status"),
            PreviewStatus::saved()
        );
        (created.id, v1_id, v2_id, v1_bytes)
    };

    let ready = temp.path().join("preview-ready.json");
    let child = spawn_helper(
        "preview_stage_and_hold",
        &json!({
            "data_dir": data_dir,
            "project_id": project_id.to_string(),
            "revision_id": v2_id.to_string(),
            "ready": ready,
        }),
    );
    let child_pid = child.id();
    assert!(
        wait_for_file(&ready, Duration::from_secs(20)),
        "preview worker did not become ready"
    );
    let info = wait_for_json(&ready, Duration::from_secs(2));
    assert_eq!(info["pid"].as_u64(), Some(u64::from(child_pid)));
    let staged_path = PathBuf::from(info["staged_path"].as_str().expect("staged path"));
    let staged_bytes = b"partial-preview-bytes-from-killed-worker";
    assert_eq!(
        fs::read(staged_path.join("preview.mp4")).expect("partial staged preview"),
        staged_bytes
    );
    let workspace_dir = data_dir.join("projects").join(project_id.to_string());
    let v2_revision_dir = workspace_dir.join("revisions").join(v2_id.to_string());
    let v1_preview = workspace_dir
        .join("revisions")
        .join(v1_id.to_string())
        .join("preview.mp4");
    assert!(!v2_revision_dir.exists(), "staged preview must not be installed early");
    assert_eq!(
        fs::read(&v1_preview).expect("v1 preview readable while worker alive"),
        v1_bytes
    );

    let status = kill_child(child, "preview worker");
    assert!(!status.success());
    assert!(
        staged_path.is_dir(),
        "SIGKILL leaves the staged preview directory behind (no Drop)"
    );

    let store = Store::open(&data_dir).expect("reopen store after preview worker killed");
    let workspace = store.get(project_id).await.expect("workspace after reopen");
    let snapshot = workspace.snapshot().await;
    assert_eq!(snapshot.revisions.len(), 2);
    assert_eq!(snapshot.current, Some(v2_id));
    assert_eq!(
        workspace.preview_status(v1_id).await.expect("v1 status"),
        PreviewStatus::playable()
    );
    assert_eq!(
        fs::read(workspace.revision_dir(v1_id).join("preview.mp4")).expect("v1 preview"),
        v1_bytes
    );
    let crashed_status = workspace.preview_status(v2_id).await.expect("v2 status");
    assert_eq!(crashed_status.state, PreviewState::Generating);
    assert!(!v2_revision_dir.exists(), "no half-installed preview directory");

    let coordinator = PreviewTaskCoordinator::new(workspace.clone());
    let crashed_task = coordinator.task(v2_id).await.expect("crashed task record");
    assert_eq!(crashed_task.state, PreviewTaskState::Generating);
    assert_eq!(crashed_task.generation, 1);
    assert_eq!(
        crashed_task.task_id.to_string(),
        info["task_id"].as_str().expect("task id")
    );

    // Product gap: no automatic crash reconciliation for active tasks. retry()
    // refuses active tasks and submit() refuses while active; an explicit
    // fail(handle) is required before retry().
    let retry_error = coordinator
        .retry(v2_id)
        .await
        .expect_err("crashed active task needs manual fail first");
    assert!(
        format!("{retry_error:#}").contains("只有失败的预览任务可以重试"),
        "unexpected retry error: {retry_error:#}"
    );
    let submit_error = coordinator
        .submit(v2_id)
        .await
        .expect_err("active task blocks submit");
    assert!(
        format!("{submit_error:#}").contains("该版本已有进行中的预览任务"),
        "unexpected submit error: {submit_error:#}"
    );
    assert_eq!(
        coordinator
            .fail(
                crashed_task.handle(),
                PreviewError::new("preview_worker_terminated", "预览进程意外终止"),
            )
            .await
            .expect("manual fail reconciliation"),
        PreviewTaskOutcome::Applied
    );
    let failed_status = workspace.preview_status(v2_id).await.expect("failed status");
    assert_eq!(failed_status.state, PreviewState::Failed);
    assert_eq!(
        failed_status.error.as_ref().map(|error| error.code.as_str()),
        Some("preview_worker_terminated")
    );

    let retry = coordinator
        .retry(v2_id)
        .await
        .expect("retry after manual fail");
    assert_eq!(retry.generation, 2);
    assert_eq!(retry.state, PreviewTaskState::Pending);
    assert_eq!(
        coordinator.start(retry.handle()).await.expect("start retry"),
        PreviewTaskOutcome::Applied
    );
    let recovered_stage = stage_preview_files(
        &workspace,
        ".recovery-v2-good-",
        &[
            ("preview.mp4", b"v2-recovered-movie"),
            ("poster.jpg", b"v2-poster"),
        ],
    );
    assert_eq!(
        coordinator
            .complete(retry.handle(), recovered_stage)
            .await
            .expect("complete retry"),
        PreviewTaskOutcome::Applied
    );
    let recovered_task = coordinator.task(v2_id).await.expect("recovered task");
    assert_eq!(recovered_task.state, PreviewTaskState::Playable);
    assert_eq!(recovered_task.generation, 2);
    assert_eq!(
        workspace.preview_status(v2_id).await.expect("v2 playable"),
        PreviewStatus::playable()
    );
    assert_eq!(
        fs::read(workspace.revision_dir(v2_id).join("preview.mp4")).expect("v2 preview"),
        b"v2-recovered-movie"
    );
    assert_eq!(
        workspace.preview_status(v1_id).await.expect("v1 still playable"),
        PreviewStatus::playable()
    );
    assert_eq!(
        fs::read(workspace.revision_dir(v1_id).join("preview.mp4")).expect("v1 preview unchanged"),
        v1_bytes
    );
    let final_snapshot = workspace.snapshot().await;
    assert_eq!(final_snapshot.revisions.len(), 2, "retry must not add versions");
    assert_eq!(final_snapshot.current, Some(v2_id));

    // Old staging is not auto-reclaimed by the product; manual cleanup is required.
    assert!(
        staged_path.is_dir(),
        "stale staged preview from killed worker remains after successful retry"
    );
    assert_eq!(
        fs::read(staged_path.join("preview.mp4")).expect("stale staged bytes"),
        staged_bytes
    );
    fs::remove_dir_all(&staged_path).expect("manual cleanup stale preview staging");
    assert!(!staged_path.exists());

    println!(
        "[t26b-preview-kill] pid={child_pid} staged partial preview for v2 then SIGKILL; v1 preview intact; v2 task stayed Generating/not Playable; retry rejected until manual fail; generation 2 repaired v2; stale staging removed manually"
    );
}

// ---------------------------------------------------------------------------
// Delivery fixture helpers for scenarios 3-5
// ---------------------------------------------------------------------------

struct ExternalPlan {
    plan: DeliveryCollectionPlan,
    source_path: PathBuf,
}

async fn make_external_plan(
    base: &Path,
    key: &str,
    logical_name: &str,
    bytes: &[u8],
) -> ExternalPlan {
    let source_dir = base.join("sources").join(key);
    fs::create_dir_all(&source_dir).expect("source dir");
    let source_path = source_dir.join(format!("{key}.mov"));
    fs::write(&source_path, bytes).expect("write external source");
    let data_dir = base.join("stores").join(key);
    let store = Store::open(&data_dir).expect("fixture store");
    let created = store
        .create(format!("T26B {key}"))
        .await
        .expect("fixture project");
    let workspace = store.get(created.id).await.expect("fixture workspace");
    let asset_id = Uuid::new_v4();
    let rev_id = Uuid::new_v4();
    let mut project = workspace.snapshot().await;
    project.name = format!("T26B {key}");
    project.rate = Some(Rate { num: 25, den: 1 });
    project.assets = vec![Asset {
        id: asset_id,
        name: logical_name.into(),
        extension: "mov".into(),
        width: 1920,
        height: 1080,
        frames: 250,
        has_audio: true,
        cuts: vec![],
        samples: vec![],
        external_path: Some(source_path.clone()),
        workspace_rel: None,
    }];
    let rev = Revision {
        id: rev_id,
        number: 1,
        parent: None,
        actor: "t26b".into(),
        turn_id: Uuid::new_v4(),
        clips: vec![Clip {
            id: Uuid::new_v4(),
            asset_id,
            in_frame: 0,
            out_frame: 100,
            start_frame: 0,
            scale: 1.0,
            focus_x: 50,
            focus_y: 50,
            speed: 1.0,
            gain_db: 0.0,
            transition_in: None,
        }],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames: 200,
        focus_frame: 0,
        mix: Mix::default(),
        overlays: vec![],
        captions: vec![],
    };
    project.revisions = vec![rev.clone()];
    project.current = Some(rev_id);
    workspace
        .update(|stored| {
            *stored = project.clone();
            Ok(())
        })
        .await
        .expect("persist fixture project");
    let plan = collect_delivery_plan(&workspace, &project, &rev);
    assert_eq!(plan.manifest.entries.len(), 1, "fixture must collect one source");
    assert!(plan.manifest.unresolved_sources.is_empty());
    drop(workspace);
    drop(store);
    ExternalPlan { plan, source_path }
}

fn spawn_delivery_pause_helper(
    plan: &DeliveryCollectionPlan,
    target: &Path,
    replace_existing: bool,
    pause_event: &str,
    ready: &Path,
) -> Child {
    let sources: serde_json::Map<String, Value> = plan
        .sources
        .iter()
        .map(|(id, path)| {
            (
                id.clone(),
                Value::String(path.to_string_lossy().into_owned()),
            )
        })
        .collect();
    spawn_helper(
        "delivery_publish_pause",
        &json!({
            "manifest": serde_json::to_value(&plan.manifest).expect("manifest JSON"),
            "sources": sources,
            "target": target,
            "replace_existing": replace_existing,
            "pause_event": pause_event,
            "ready": ready,
        }),
    )
}

// ---------------------------------------------------------------------------
// Scenario 3: delivery child SIGKILL mid-staging copy
// ---------------------------------------------------------------------------

#[tokio::test]
async fn t26b_killed_delivery_publisher_preserves_old_package_and_leaves_stale_staging() {
    let base = tempfile::tempdir().expect("tempdir");
    let out = base.path().join("out");
    fs::create_dir_all(&out).expect("out dir");
    let target = out.join("delivery-package");

    let old = make_external_plan(base.path(), "old", "旧交付.mov", b"OLD-DELIVERY-BYTES").await;
    let initial = publish_delivery_package(&old.plan, &target).expect("seed old package");
    assert!(initial.report.published);
    let old_tree = snapshot_tree(&target);
    assert!(reconnect_delivery_manifest(&old.plan.manifest, &target).all_reconnected);

    let new_bytes = deterministic_bytes(31, 160 * 1024);
    let new = make_external_plan(base.path(), "new", "新交付.mov", &new_bytes).await;
    assert_eq!(new.plan.manifest.entries.len(), 1);

    let ready = base.path().join("delivery-staging-ready.json");
    let child = spawn_delivery_pause_helper(&new.plan, &target, true, "during_copy", &ready);
    let child_pid = child.id();
    assert!(
        wait_for_file(&ready, Duration::from_secs(20)),
        "delivery helper did not reach DuringCopyFile"
    );
    let info = wait_for_json(&ready, Duration::from_secs(2));
    assert_eq!(info["pid"].as_u64(), Some(u64::from(child_pid)));
    assert_eq!(info["event"].as_str(), Some("during_copy"));
    let staging_path = PathBuf::from(info["staging_dir"].as_str().expect("staging dir"));
    let staging_name = staging_path
        .file_name()
        .and_then(|name| name.to_str())
        .expect("staging name")
        .to_string();
    assert!(
        staging_name.starts_with(DELIVERY_STAGING_PREFIX),
        "staging name={staging_name}"
    );
    assert!(staging_path.starts_with(&out));
    let written = info["bytes_written"].as_u64().expect("bytes_written");
    let total = info["total_bytes"].as_u64().expect("total_bytes");
    assert!(
        written > 0 && written < total,
        "hook must pause mid-copy, got {written}/{total}"
    );
    assert_eq!(
        snapshot_tree(&target),
        old_tree,
        "old target must stay byte-identical while new package is staged"
    );

    let status = kill_child(child, "delivery staging kill");
    assert!(!status.success());
    assert!(
        staging_path.is_dir(),
        "SIGKILL leaves staging directory behind (Drop guard did not run)"
    );
    assert!(
        !snapshot_tree(&staging_path).is_empty(),
        "staging should retain partially copied media"
    );
    assert!(
        !staging_path.join(DELIVERY_MANIFEST_FILENAME).exists(),
        "mid-copy staging must not contain manifest"
    );
    assert!(
        !staging_path.join(DELIVERY_PUBLISH_REPORT_JSON).exists(),
        "mid-copy staging must not contain a success report"
    );
    let staging_reconnect = reconnect_delivery_manifest(&new.plan.manifest, &staging_path);
    assert!(
        !staging_reconnect.all_reconnected,
        "partial staging must not be recognized as a delivered package: {staging_reconnect:?}"
    );

    // Old target remains complete and reconnectable; only the stale staging remains.
    assert_eq!(snapshot_tree(&target), old_tree);
    assert!(reconnect_delivery_manifest(&old.plan.manifest, &target).all_reconnected);
    assert_eq!(transient_entries(&out), vec![staging_name.clone()]);

    // Default publish still refuses to overwrite the old target and creates no new staging.
    let conflict = publish_delivery_package(&new.plan, &target)
        .expect_err("default publish must conflict with existing old target");
    assert_eq!(conflict.kind(), DeliveryPublishFailureKind::OutputConflict);
    assert!(!conflict.report.published);
    assert_eq!(snapshot_tree(&target), old_tree);
    assert_eq!(
        transient_entries(&out),
        vec![staging_name.clone()],
        "failed default publish must not create or clean staging"
    );
    assert!(staging_path.is_dir());

    // Explicit replace succeeds after the crash; new package verifies, old is replaced.
    let replaced = publish_delivery_package_with(
        &new.plan,
        &target,
        DeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect("replace publish after killed publisher");
    assert!(replaced.report.published);
    assert!(replaced.replaced_existing);
    assert!(replaced.report.backup_leftover.is_none());
    assert_ne!(snapshot_tree(&target), old_tree);
    assert!(reconnect_delivery_manifest(&new.plan.manifest, &target).all_reconnected);
    assert!(!reconnect_delivery_manifest(&old.plan.manifest, &target).all_reconnected);
    let entry = &new.plan.manifest.entries[0];
    assert_eq!(
        fs::read(target.join(&entry.relative_path)).expect("published new media"),
        new_bytes
    );

    // T20-B gap: stale SIGKILL staging is not auto-recovered by the next publish.
    assert!(
        staging_path.is_dir(),
        "stale staging remains after next successful publish; manual cleanup required"
    );
    assert!(
        !staging_path.join(DELIVERY_PUBLISH_REPORT_JSON).exists(),
        "stale mid-copy staging still carries no success marker"
    );
    assert_eq!(transient_entries(&out), vec![staging_name.clone()]);
    fs::remove_dir_all(&staging_path).expect("manual cleanup stale delivery staging");
    assert!(transient_entries(&out).is_empty());
    assert_eq!(entry_names(&out), vec!["delivery-package".to_string()]);

    println!(
        "[t26b-delivery-staging-kill] pid={child_pid} paused mid-copy at {written}/{total}; old package intact; default retry conflicted; replace published new package; stale staging {staging_name} was not auto-cleaned and required manual removal"
    );
}

// ---------------------------------------------------------------------------
// Scenario 4: delivery child SIGKILL after old target moved to hidden backup
// ---------------------------------------------------------------------------

#[tokio::test]
async fn t26b_killed_delivery_after_backup_move_requires_manual_restore_then_retry() {
    let base = tempfile::tempdir().expect("tempdir");
    let out = base.path().join("out");
    fs::create_dir_all(&out).expect("out dir");
    let target = out.join("delivery-package");

    let old = make_external_plan(base.path(), "old", "旧交付.mov", b"OLD-BACKUP-BYTES").await;
    publish_delivery_package(&old.plan, &target).expect("seed old package");
    let old_tree = snapshot_tree(&target);
    let new_bytes = deterministic_bytes(41, 96 * 1024);
    let new = make_external_plan(base.path(), "new", "新交付.mov", &new_bytes).await;

    let ready = base.path().join("delivery-backup-ready.json");
    let child = spawn_delivery_pause_helper(&new.plan, &target, true, "after_backup_move", &ready);
    let child_pid = child.id();
    assert!(
        wait_for_file(&ready, Duration::from_secs(20)),
        "delivery helper did not reach AfterBackupMove"
    );
    let info = wait_for_json(&ready, Duration::from_secs(2));
    assert_eq!(info["pid"].as_u64(), Some(u64::from(child_pid)));
    assert_eq!(info["event"].as_str(), Some("after_backup_move"));
    let staging_path = PathBuf::from(info["staging_dir"].as_str().expect("staging dir"));
    let staging_name = staging_path
        .file_name()
        .and_then(|name| name.to_str())
        .expect("staging name")
        .to_string();
    assert!(staging_name.starts_with(DELIVERY_STAGING_PREFIX));
    assert!(
        fs::symlink_metadata(&target).is_err(),
        "target is temporarily absent between backup and staging rename"
    );

    let status = kill_child(child, "delivery after backup kill");
    assert!(!status.success());

    // SIGKILL between the two renames: no Drop guard restores the backup.
    assert!(
        fs::symlink_metadata(&target).is_err(),
        "target remains absent after SIGKILL in backup window"
    );
    let backup_names: Vec<String> = entry_names(&out)
        .into_iter()
        .filter(|name| name.starts_with(DELIVERY_BACKUP_PREFIX))
        .collect();
    assert_eq!(backup_names.len(), 1, "backup entries: {backup_names:?}");
    let backup_path = out.join(&backup_names[0]);
    assert!(backup_path.is_dir());
    assert_eq!(
        snapshot_tree(&backup_path),
        old_tree,
        "hidden backup contains byte-complete old package"
    );
    assert!(staging_path.is_dir(), "verified staging directory remains");
    assert!(staging_path.join(DELIVERY_MANIFEST_FILENAME).is_file());
    assert!(
        !reconnect_delivery_manifest(&old.plan.manifest, &target).all_reconnected,
        "old package is no longer at target after crash"
    );
    assert!(
        reconnect_delivery_manifest(&new.plan.manifest, &staging_path).all_reconnected,
        "staged new package itself is complete but unpublished"
    );

    // No automatic recovery occurs on Store/open or directory scan; old package
    // is recovered by an explicit manual rename from the hidden backup.
    fs::rename(&backup_path, &target).expect("manual restore old package from backup");
    assert!(!backup_path.exists());
    assert_eq!(snapshot_tree(&target), old_tree);
    assert!(reconnect_delivery_manifest(&old.plan.manifest, &target).all_reconnected);

    // Retry publish with explicit replacement now succeeds; stale staging from the
    // killed child is still not auto-recovered and must be removed manually.
    let retried = publish_delivery_package_with(
        &new.plan,
        &target,
        DeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect("retry publish after manual restore");
    assert!(retried.report.published);
    assert!(retried.replaced_existing);
    assert!(retried.report.backup_leftover.is_none());
    assert!(reconnect_delivery_manifest(&new.plan.manifest, &target).all_reconnected);
    assert!(!reconnect_delivery_manifest(&old.plan.manifest, &target).all_reconnected);
    let entry = &new.plan.manifest.entries[0];
    assert_eq!(
        fs::read(target.join(&entry.relative_path)).expect("published new media"),
        new_bytes
    );
    assert!(staging_path.is_dir(), "stale staging from killed publish remains");
    assert_eq!(transient_entries(&out), vec![staging_name.clone()]);
    fs::remove_dir_all(&staging_path).expect("manual cleanup stale staging");
    assert!(transient_entries(&out).is_empty());
    assert_eq!(entry_names(&out), vec!["delivery-package".to_string()]);

    println!(
        "[t26b-delivery-backup-kill] pid={child_pid} killed after backup move: target absent, old package only in {}; manual restore revalidated; replace publish succeeded; stale staging {staging_name} manually removed",
        backup_names[0]
    );
}

// ---------------------------------------------------------------------------
// Scenario 5a: snapshot captured, source removed before delivery collection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn t26b_source_removed_after_snapshot_blocks_collection_and_publish_until_restored() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("data");
    let store = Store::open(&data_dir).expect("open store");
    let created = store
        .create("T26B 快照后源消失".into())
        .await
        .expect("create project");
    let workspace = store.get(created.id).await.expect("workspace");
    let asset_id = Uuid::new_v4();
    let source_bytes = b"normalized-source-bytes";
    let media_path = workspace
        .dir
        .join("media")
        .join(format!("{asset_id}.mov"));
    fs::write(&media_path, source_bytes).expect("write normalized source");

    let mut project = workspace.snapshot().await;
    project.name = "T26B 快照后源消失".into();
    project.rate = Some(Rate { num: 25, den: 1 });
    project.assets = vec![Asset {
        id: asset_id,
        name: "A.mov".into(),
        extension: "mov".into(),
        width: 1920,
        height: 1080,
        frames: 100,
        has_audio: true,
        cuts: vec![],
        samples: vec![],
        external_path: None,
        workspace_rel: None,
    }];
    let revision = Revision {
        id: Uuid::new_v4(),
        number: 1,
        parent: None,
        actor: "t26b".into(),
        turn_id: Uuid::new_v4(),
        clips: vec![Clip {
            id: Uuid::new_v4(),
            asset_id,
            in_frame: 0,
            out_frame: 50,
            start_frame: 0,
            scale: 1.0,
            focus_x: 50,
            focus_y: 50,
            speed: 1.0,
            gain_db: 0.0,
            transition_in: None,
        }],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames: 100,
        focus_frame: 0,
        mix: Mix::default(),
        overlays: vec![],
        captions: vec![],
    };
    project.revisions = vec![revision.clone()];
    project.current = Some(revision.id);
    workspace
        .update(|stored| {
            *stored = project.clone();
            Ok(())
        })
        .await
        .expect("persist snapshot fixture");

    let snapshot = build_export_snapshot(&workspace, &project, &revision);
    assert_eq!(snapshot.materials.len(), 1);
    assert_eq!(
        snapshot.materials[0].source_status,
        SnapshotSourceStatus::Available
    );
    assert_eq!(
        snapshot.clips[0].delivery.status,
        SnapshotDeliveryStatus::Editable
    );
    assert_eq!(snapshot.path_collection().paths, vec![media_path.clone()]);

    // Source disappears after snapshot capture but before collection.
    fs::remove_file(&media_path).expect("remove source after snapshot");
    let missing_plan = collect_delivery_plan_from_snapshot(&snapshot);
    assert!(missing_plan.manifest.entries.is_empty());
    assert_eq!(missing_plan.manifest.unresolved_sources.len(), 1);
    let unresolved = &missing_plan.manifest.unresolved_sources[0];
    assert_eq!(unresolved.material_id, asset_id);
    assert_eq!(unresolved.reason, DeliveryUnresolvedReason::MissingSource);
    assert!(!unresolved.recovery_steps.is_empty());
    assert!(missing_plan.sources.is_empty());

    let out = temp.path().join("out");
    fs::create_dir_all(&out).expect("out dir");
    let target = out.join("snapshot-delivery");
    let error = publish_delivery_package(&missing_plan, &target)
        .expect_err("missing source must block publication");
    assert_eq!(error.kind(), DeliveryPublishFailureKind::SourceMissing);
    assert_eq!(error.code(), "source_missing");
    assert!(error.retryable());
    assert!(!error.report.published);
    assert!(!target.exists());
    assert!(transient_entries(&out).is_empty());

    // Restoring the source lets collection re-read it and publish succeeds.
    fs::write(&media_path, source_bytes).expect("restore normalized source");
    let restored_plan = collect_delivery_plan_from_snapshot(&snapshot);
    assert_eq!(restored_plan.manifest.entries.len(), 1);
    assert!(restored_plan.manifest.unresolved_sources.is_empty());
    let published =
        publish_delivery_package(&restored_plan, &target).expect("publish after restoring source");
    assert!(published.report.published);
    assert!(reconnect_delivery_manifest(&restored_plan.manifest, &target).all_reconnected);
    let entry = &restored_plan.manifest.entries[0];
    assert_eq!(
        fs::read(target.join(&entry.relative_path)).expect("packaged media"),
        source_bytes
    );

    println!(
        "[t26b-snapshot-remove] snapshot material Available/Editable before deletion; collect reported unresolved MissingSource; publish refused; restore allowed collection and publication with {source_bytes:?}"
    );
}

// ---------------------------------------------------------------------------
// Scenario 5b: collected source truncated/symlinked/tampered before publish
// ---------------------------------------------------------------------------

#[tokio::test]
async fn t26b_source_changed_or_symlink_after_collection_blocks_publish_until_restored() {
    let base = tempfile::tempdir().expect("tempdir");
    let out = base.path().join("out");
    fs::create_dir_all(&out).expect("out dir");
    let target = out.join("delivery-package");

    let old = make_external_plan(base.path(), "old", "旧包.mov", b"OLD-SAFE-PACKAGE").await;
    publish_delivery_package(&old.plan, &target).expect("seed old package");
    let old_tree = snapshot_tree(&target);
    assert!(reconnect_delivery_manifest(&old.plan.manifest, &target).all_reconnected);

    let new_bytes = deterministic_bytes(53, 48 * 1024);
    let new = make_external_plan(base.path(), "new", "新素材.mov", &new_bytes).await;
    let source = new.source_path.clone();

    // Fault 1: truncate source after collection -> source_changed.
    fs::write(&source, &new_bytes[..new_bytes.len() / 2]).expect("truncate source");
    let truncated = publish_delivery_package_with(
        &new.plan,
        &target,
        DeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect_err("truncated source must be rejected");
    assert_eq!(truncated.kind(), DeliveryPublishFailureKind::SourceChanged);
    assert_eq!(truncated.code(), "source_changed");
    assert!(truncated.retryable());
    assert!(!truncated.report.published);
    assert!(truncated.failure().staging_leftover.is_none());
    assert!(!truncated.failure().manual_recovery.is_empty());
    assert_eq!(snapshot_tree(&target), old_tree);
    assert!(transient_entries(&out).is_empty());
    assert!(reconnect_delivery_manifest(&old.plan.manifest, &target).all_reconnected);

    // Fault 2 (Unix): replace source path with a symlink to identical bytes.
    #[cfg(unix)]
    {
        let alias = base.path().join("sources").join("new").join("alias.mov");
        fs::write(&alias, &new_bytes).expect("write symlink target");
        fs::remove_file(&source).expect("remove source for symlink replacement");
        std::os::unix::fs::symlink(&alias, &source).expect("replace source with symlink");
        let symlinked = publish_delivery_package_with(
            &new.plan,
            &target,
            DeliveryPackageOptions::new().with_replace_existing(true),
        )
        .expect_err("symlink source must be rejected");
        assert_eq!(
            symlinked.kind(),
            DeliveryPublishFailureKind::SourceNotRegular
        );
        assert_eq!(symlinked.code(), "source_not_regular");
        assert!(symlinked.retryable());
        assert!(!symlinked.report.published);
        assert!(symlinked.failure().staging_leftover.is_none());
        assert_eq!(snapshot_tree(&target), old_tree);
        assert!(transient_entries(&out).is_empty());
        assert!(reconnect_delivery_manifest(&old.plan.manifest, &target).all_reconnected);
        assert!(
            fs::symlink_metadata(&source)
                .expect("symlink metadata")
                .file_type()
                .is_symlink(),
            "publish must not remove/replace the source symlink"
        );
        fs::remove_file(&source).expect("remove source symlink");
        fs::write(&source, &new_bytes).expect("restore real source file");
    }

    // Fault 3: same-length but different bytes -> SHA mismatch/source_changed.
    let mut tampered = new_bytes.clone();
    tampered[0] ^= 0xff;
    assert_eq!(tampered.len(), new_bytes.len());
    fs::write(&source, &tampered).expect("tamper source same length");
    let changed = publish_delivery_package_with(
        &new.plan,
        &target,
        DeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect_err("tampered source must be rejected");
    assert_eq!(changed.kind(), DeliveryPublishFailureKind::SourceChanged);
    assert_eq!(changed.code(), "source_changed");
    assert!(changed.retryable());
    assert!(!changed.report.published);
    assert!(changed.failure().staging_leftover.is_none());
    assert_eq!(snapshot_tree(&target), old_tree);
    assert!(transient_entries(&out).is_empty());
    assert!(reconnect_delivery_manifest(&old.plan.manifest, &target).all_reconnected);

    // Restore exact source bytes: retry succeeds and replaces old package.
    fs::write(&source, &new_bytes).expect("restore exact source bytes");
    let published = publish_delivery_package_with(
        &new.plan,
        &target,
        DeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect("publish after restoring source");
    assert!(published.report.published);
    assert!(published.replaced_existing);
    assert!(published.report.backup_leftover.is_none());
    assert!(reconnect_delivery_manifest(&new.plan.manifest, &target).all_reconnected);
    assert!(!reconnect_delivery_manifest(&old.plan.manifest, &target).all_reconnected);
    assert!(transient_entries(&out).is_empty());
    let entry = &new.plan.manifest.entries[0];
    assert_eq!(
        fs::read(target.join(&entry.relative_path)).expect("published restored media"),
        new_bytes
    );

    println!(
        "[t26b-source-change] after collection: truncate->source_changed, {}; same-length tamper->source_changed; old package stayed reconnectable through every fault; restore -> publish succeeded",
        if cfg!(unix) { "symlink->source_not_regular" } else { "symlink skipped (non-Unix)" }
    );
}
