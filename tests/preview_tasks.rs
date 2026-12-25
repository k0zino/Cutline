//! T08-B: version-bound preview tasks, stale-result rejection, retries,
//! legacy project compatibility, and separate measured commit/preview timings.

use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use cutline::{
    agent::Provider,
    api,
    media::{EngineStatus, Engines},
    preview_tasks::{
        PreviewTaskCoordinator, PreviewTaskOutcome, PreviewTaskState, TaskClock,
    },
    project::{
        Caption, CaptionColor, CaptionPosition, CaptionStyle, PreviewError, PreviewState,
        PreviewStatus, Revision, Status, Turn,
    },
    store::{Store, Workspace},
    time::Rate,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

struct Fixture {
    _temp: tempfile::TempDir,
    data_dir: PathBuf,
    store: Store,
    workspace: Arc<Workspace>,
    project_id: Uuid,
}

impl Fixture {
    async fn new(name: &str) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let data_dir = temp.path().join("data");
        let store = Store::open(&data_dir).expect("open store");
        let created = store.create(name.into()).await.expect("create project");
        let project_id = created.id;
        let workspace = store.get(project_id).await.expect("workspace");
        Self { _temp: temp, data_dir, store, workspace, project_id }
    }

    async fn reopen(self) -> Self {
        let Self { _temp, data_dir, store, workspace, project_id } = self;
        drop(workspace);
        drop(store);
        let store = Store::open(&data_dir).expect("reopen store");
        let workspace = store.get(project_id).await.expect("workspace after reopen");
        Self { _temp, data_dir, store, workspace, project_id }
    }
}

struct TestResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl TestResponse {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    fn header(&self, name: header::HeaderName) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }
}

fn test_router(store: Store, port: u16) -> Router {
    let provider = Provider::from_env().expect("default provider config");
    let app = Arc::new(api::App {
        store,
        engines: Engines::from_env(),
        health: EngineStatus { filmcraft: false, ffmpeg: false, ffprobe: false },
        provider: tokio::sync::RwLock::new(provider),
        pi: None,
    });
    api::routes(app, port)
}

async fn send(router: &Router, request: Request<Body>) -> TestResponse {
    let response = router.clone().oneshot(request).await.expect("router request");
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read response body")
        .to_vec();
    TestResponse { status, headers, body }
}

async fn get(router: &Router, port: u16, path: &str) -> TestResponse {
    let request = Request::builder()
        .method("GET")
        .uri(path)
        .header(header::HOST, format!("127.0.0.1:{port}"))
        .body(Body::empty())
        .expect("build GET request");
    send(router, request).await
}

async fn post_json(router: &Router, port: u16, path: &str, body: &Value) -> TestResponse {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::HOST, format!("127.0.0.1:{port}"))
        .header("x-cutline-client", "local")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("build POST request");
    send(router, request).await
}

async fn begin_turn(workspace: &Workspace, text: &str) -> Turn {
    let turn = Turn::new(text.into(), None, None);
    workspace
        .begin(turn.clone(), CancellationToken::new())
        .await
        .expect("begin turn");
    turn
}

fn caption(start_frame: i64, end_frame: i64, text: &str) -> Caption {
    Caption {
        transcript_asset: None,
        id: Uuid::new_v4(),
        start_frame,
        end_frame,
        text: text.into(),
        style: CaptionStyle::Subtitle,
        position: CaptionPosition::Bottom,
        color: CaptionColor::White,
        size: 100,
        highlight: None,
    }
}

fn revision(
    number: usize,
    parent: Option<Uuid>,
    turn_id: Uuid,
    frames: i64,
    captions: Vec<Caption>,
) -> Revision {
    Revision {
        id: Uuid::new_v4(),
        number,
        parent,
        actor: "test".into(),
        turn_id,
        clips: vec![],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames,
        focus_frame: 0,
        mix: Default::default(),
        overlays: vec![],
        captions,
    }
}

async fn save_revision(
    workspace: &Workspace,
    number: usize,
    parent: Option<Uuid>,
    frames: i64,
    captions: Vec<Caption>,
) -> Uuid {
    let turn = begin_turn(workspace, &format!("保存 v{number}")).await;
    let revision = revision(number, parent, turn.id, frames, captions);
    let id = revision.id;
    workspace.save_revision_only(revision).await.expect("save revision without preview");
    workspace.finish(turn.id, Status::Done, None).await;
    id
}

fn stage_files(workspace: &Workspace, files: &[(&str, &[u8])]) -> tempfile::TempDir {
    let revisions_dir = workspace.dir.join("revisions");
    std::fs::create_dir_all(&revisions_dir).expect("revisions dir");
    let staged = tempfile::Builder::new()
        .prefix(".preview-task-")
        .tempdir_in(&revisions_dir)
        .expect("staged preview dir");
    for (name, bytes) in files {
        std::fs::write(staged.path().join(name), bytes).expect("write staged file");
    }
    staged
}

fn stage_preview(workspace: &Workspace, movie: &[u8], poster: &[u8]) -> tempfile::TempDir {
    stage_files(workspace, &[("preview.mp4", movie), ("poster.jpg", poster)])
}

struct StepClock {
    next: AtomicU64,
    step: u64,
}

impl StepClock {
    fn new(start: u64, step: u64) -> Self {
        Self { next: AtomicU64::new(start), step }
    }
}

impl TaskClock for StepClock {
    fn now_ms(&self) -> u64 {
        self.next.fetch_add(self.step, Ordering::SeqCst)
    }
}

struct ScriptedClock {
    times: Mutex<VecDeque<u64>>,
}

impl ScriptedClock {
    fn new(times: &[u64]) -> Self {
        Self { times: Mutex::new(times.iter().copied().collect()) }
    }
}

impl TaskClock for ScriptedClock {
    fn now_ms(&self) -> u64 {
        self.times
            .lock()
            .expect("scripted clock lock")
            .pop_front()
            .expect("scripted clock exhausted")
    }
}

#[tokio::test]
async fn task_binds_revision_and_transitions_pending_generating_playable() {
    let mut fixture = Fixture::new("任务绑定版本").await;
    let v1_id = save_revision(&fixture.workspace, 1, None, 75, vec![]).await;
    let v2_id = save_revision(&fixture.workspace, 2, Some(v1_id), 50, vec![]).await;
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v2_id));

    let clock = Arc::new(StepClock::new(10_000, 25));
    let coordinator =
        PreviewTaskCoordinator::with_clock(fixture.workspace.clone(), clock.clone());

    assert!(coordinator.submit(Uuid::new_v4()).await.is_err(), "unknown revision must not create a task");

    // Binding is by explicit revision id, not by current.
    let v1_task = coordinator.submit(v1_id).await.expect("submit v1 task");
    assert_eq!(v1_task.revision_id, v1_id);
    assert_eq!(v1_task.generation, 1);
    assert_eq!(v1_task.state, PreviewTaskState::Pending);
    assert_eq!(v1_task.created_at_ms, 10_025);
    assert_eq!(v1_task.started_at_ms, None);
    assert_eq!(v1_task.finished_at_ms, None);
    assert_eq!(v1_task.error, None);
    assert_eq!(v1_task.preview_elapsed_ms, None);
    assert_eq!(fixture.workspace.preview_status(v1_id).await.expect("v1 status"), PreviewStatus::pending());
    assert_eq!(fixture.workspace.preview_status(v2_id).await.expect("v2 status"), PreviewStatus::saved());
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v2_id));

    // A second active task for the same revision is rejected without mutation.
    assert!(coordinator.submit(v1_id).await.is_err());

    let v2_task = coordinator.submit(v2_id).await.expect("submit v2 task independently");
    assert_eq!(v2_task.revision_id, v2_id);
    assert_eq!(v2_task.generation, 1);
    assert_eq!(v2_task.state, PreviewTaskState::Pending);
    assert_eq!(fixture.workspace.preview_status(v1_id).await.expect("v1 still pending"), PreviewStatus::pending());
    assert_eq!(fixture.workspace.preview_status(v2_id).await.expect("v2 pending"), PreviewStatus::pending());

    // Starting v1 only changes v1.
    assert_eq!(
        coordinator.start(v1_task.handle()).await.expect("start v1"),
        PreviewTaskOutcome::Applied,
    );
    let v1_generating = coordinator.task(v1_id).await.expect("v1 task");
    assert_eq!(v1_generating.state, PreviewTaskState::Generating);
    assert_eq!(v1_generating.started_at_ms, Some(10_100));
    assert_eq!(v1_generating.finished_at_ms, None);
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("v1 generating"),
        PreviewStatus::generating(),
    );
    assert_eq!(
        fixture.workspace.preview_status(v2_id).await.expect("v2 unaffected"),
        PreviewStatus::pending(),
    );
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v2_id));

    let staged = stage_preview(&fixture.workspace, b"v1-movie", b"v1-poster");
    assert_eq!(
        coordinator.complete(v1_generating.handle(), staged).await.expect("complete v1"),
        PreviewTaskOutcome::Applied,
    );
    let v1_playable = coordinator.task(v1_id).await.expect("v1 task after complete");
    assert_eq!(v1_playable.state, PreviewTaskState::Playable);
    assert_eq!(v1_playable.finished_at_ms, Some(10_125));
    assert_eq!(v1_playable.preview_elapsed_ms, Some(25));
    assert_eq!(v1_playable.error, None);
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("v1 playable"),
        PreviewStatus::playable(),
    );
    assert_eq!(
        fixture.workspace.preview_status(v2_id).await.expect("v2 still pending"),
        PreviewStatus::pending(),
    );
    assert_eq!(
        std::fs::read(fixture.workspace.revision_dir(v1_id).join("preview.mp4")).expect("v1 movie"),
        b"v1-movie",
    );
    assert_eq!(
        std::fs::read(fixture.workspace.revision_dir(v1_id).join("poster.jpg")).expect("v1 poster"),
        b"v1-poster",
    );
    assert!(!fixture.workspace.revision_dir(v2_id).exists());
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v2_id));

    // Late duplicate completion for an already Playable task is rejected.
    let late = stage_preview(&fixture.workspace, b"v1-late-overwrite", b"v1-late-poster");
    assert_eq!(
        coordinator.complete(v1_playable.handle(), late).await.expect("late complete"),
        PreviewTaskOutcome::Stale,
    );
    assert_eq!(
        std::fs::read(fixture.workspace.revision_dir(v1_id).join("preview.mp4")).expect("v1 movie unchanged"),
        b"v1-movie",
    );
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("v1 still playable"),
        PreviewStatus::playable(),
    );

    let timing = coordinator.timing(v1_id).await.expect("v1 timing");
    assert_eq!(timing.preview_elapsed_ms, Some(25));
    assert!(timing.commit_elapsed_ms.is_some(), "commit timing is measured separately");

    drop(coordinator);
    fixture = fixture.reopen().await;
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.current, Some(v2_id));
    assert_eq!(snapshot.revisions.len(), 2);
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("v1 after restart"),
        PreviewStatus::playable(),
    );
    assert_eq!(
        fixture.workspace.preview_status(v2_id).await.expect("v2 after restart"),
        PreviewStatus::pending(),
    );
    let persisted_task = snapshot.preview_tasks.get(&v1_id).expect("persisted v1 task");
    assert_eq!(persisted_task.state, PreviewTaskState::Playable);
    assert_eq!(persisted_task.generation, 1);
    assert_eq!(persisted_task.preview_elapsed_ms, Some(25));
    assert_eq!(snapshot.timings.get(&v1_id).and_then(|t| t.preview_elapsed_ms), Some(25));
    assert!(snapshot.timings.get(&v1_id).and_then(|t| t.commit_elapsed_ms).is_some());
}

#[tokio::test]
async fn failed_task_keeps_version_and_retry_rejects_old_generation_late_results() {
    let mut fixture = Fixture::new("失败重试保留版本").await;
    let v1_id = save_revision(
        &fixture.workspace,
        1,
        None,
        75,
        vec![caption(5, 25, "第一版字幕")],
    ).await;
    let clock = Arc::new(StepClock::new(50_000, 100));
    let coordinator =
        PreviewTaskCoordinator::with_clock(fixture.workspace.clone(), clock.clone());

    let first = coordinator.submit(v1_id).await.expect("submit v1 preview");
    assert_eq!(first.generation, 1);
    assert_eq!(
        coordinator.start(first.handle()).await.expect("start first"),
        PreviewTaskOutcome::Applied,
    );
    let failure = PreviewError::new("ffmpeg_exit", "局部预览编码失败");
    assert_eq!(
        coordinator.fail(first.handle(), failure.clone()).await.expect("fail first"),
        PreviewTaskOutcome::Applied,
    );
    let failed = coordinator.task(v1_id).await.expect("failed task");
    assert_eq!(failed.state, PreviewTaskState::Failed);
    assert_eq!(failed.error, Some(failure.clone()));
    assert_eq!(failed.started_at_ms, Some(50_100));
    assert_eq!(failed.finished_at_ms, Some(50_200));
    assert_eq!(failed.preview_elapsed_ms, Some(100));
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("failed status"),
        PreviewStatus::failed(failure.clone()),
    );
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.current, Some(v1_id), "preview failure must not move current");
    assert_eq!(snapshot.revisions.len(), 1, "preview failure must keep the saved revision");
    assert_eq!(snapshot.turns.last().expect("turn").revision, Some(v1_id));
    assert!(!fixture.workspace.revision_dir(v1_id).join("preview.mp4").exists());

    // Failure remains readable after reopening the project.
    drop(coordinator);
    fixture = fixture.reopen().await;
    let reopened_snapshot = fixture.workspace.snapshot().await;
    assert_eq!(reopened_snapshot.current, Some(v1_id));
    assert_eq!(reopened_snapshot.revisions.len(), 1);
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("failed after restart"),
        PreviewStatus::failed(failure.clone()),
    );
    assert_eq!(
        reopened_snapshot.preview_tasks.get(&v1_id).map(|task| task.state),
        Some(PreviewTaskState::Failed),
    );

    let coordinator =
        PreviewTaskCoordinator::with_clock(fixture.workspace.clone(), clock.clone());
    let retry = coordinator.retry(v1_id).await.expect("retry failed preview");
    assert_eq!(retry.revision_id, v1_id);
    assert_eq!(retry.generation, 2);
    assert_ne!(retry.task_id, first.task_id);
    assert_eq!(retry.state, PreviewTaskState::Pending);
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1, "retry must not duplicate version");
    assert_eq!(fixture.workspace.preview_status(v1_id).await.expect("pending after retry"), PreviewStatus::pending());

    // Old generation results/failures arriving after retry are ignored.
    let old_stage = stage_preview(&fixture.workspace, b"old-generation-movie", b"old-generation-poster");
    assert_eq!(
        coordinator.complete(first.handle(), old_stage).await.expect("old late complete"),
        PreviewTaskOutcome::Stale,
    );
    assert!(!fixture.workspace.revision_dir(v1_id).join("preview.mp4").exists());
    assert_eq!(coordinator.task(v1_id).await.expect("new task pending").state, PreviewTaskState::Pending);
    assert_eq!(
        coordinator.fail(first.handle(), PreviewError::new("late_failure", "晚到失败")).await.expect("old late fail"),
        PreviewTaskOutcome::Stale,
    );
    assert_eq!(coordinator.task(v1_id).await.expect("new task still pending").state, PreviewTaskState::Pending);
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("still pending"),
        PreviewStatus::pending(),
    );

    assert_eq!(
        coordinator.start(retry.handle()).await.expect("start retry"),
        PreviewTaskOutcome::Applied,
    );
    let retry_started = coordinator.task(v1_id).await.expect("retry generating");
    assert_eq!(retry_started.state, PreviewTaskState::Generating);
    let new_stage = stage_preview(&fixture.workspace, b"retry-good-movie", b"retry-good-poster");
    assert_eq!(
        coordinator.complete(retry_started.handle(), new_stage).await.expect("complete retry"),
        PreviewTaskOutcome::Applied,
    );
    let playable = coordinator.task(v1_id).await.expect("retry playable");
    assert_eq!(playable.state, PreviewTaskState::Playable);
    assert_eq!(playable.generation, 2);
    assert_eq!(playable.error, None);
    assert_eq!(playable.preview_elapsed_ms, Some(100));
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("playable after retry"),
        PreviewStatus::playable(),
    );
    assert_eq!(
        std::fs::read(fixture.workspace.revision_dir(v1_id).join("preview.mp4")).expect("retry movie"),
        b"retry-good-movie",
    );

    // Old generation cannot overwrite the successful retry after the fact.
    let late_old_stage = stage_preview(&fixture.workspace, b"old-late-overwrite", b"old-late-poster");
    assert_eq!(
        coordinator.complete(retry_started.handle(), late_old_stage).await.expect("old late after success"),
        PreviewTaskOutcome::Stale,
    );
    assert_eq!(
        coordinator.fail(retry_started.handle(), PreviewError::new("late_failure", "晚到失败2")).await.expect("old late fail after success"),
        PreviewTaskOutcome::Stale,
    );
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.current, Some(v1_id));
    assert_eq!(snapshot.revisions.len(), 1);
    assert_eq!(snapshot.preview_tasks.get(&v1_id).expect("latest task").generation, 2);
    assert_eq!(
        snapshot.preview_tasks.get(&v1_id).expect("latest task").state,
        PreviewTaskState::Playable,
    );
    assert_eq!(snapshot.timings.get(&v1_id).and_then(|t| t.preview_elapsed_ms), Some(100));
    assert_eq!(
        std::fs::read(fixture.workspace.revision_dir(v1_id).join("preview.mp4")).expect("movie unchanged"),
        b"retry-good-movie",
    );

    // Only failed tasks can be retried.
    assert!(coordinator.retry(v1_id).await.is_err());

    drop(coordinator);
    fixture = fixture.reopen().await;
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.current, Some(v1_id));
    assert_eq!(snapshot.revisions.len(), 1);
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("playable after restart"),
        PreviewStatus::playable(),
    );
    assert_eq!(snapshot.preview_tasks.get(&v1_id).expect("persisted task").generation, 2);
    assert_eq!(snapshot.preview_tasks.get(&v1_id).expect("persisted task").state, PreviewTaskState::Playable);
}

#[tokio::test]
async fn late_v1_preview_after_v2_keeps_v2_current_and_downloadable() {
    let fixture = Fixture::new("v1 晚于 v2 返回").await;
    let v1_id = save_revision(
        &fixture.workspace,
        1,
        None,
        75,
        vec![caption(5, 25, "第一版字幕")],
    ).await;
    let v2_id = save_revision(
        &fixture.workspace,
        2,
        Some(v1_id),
        50,
        vec![caption(5, 25, "第二版字幕")],
    ).await;
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v2_id));

    let clock = Arc::new(StepClock::new(100_000, 10));
    let coordinator =
        PreviewTaskCoordinator::with_clock(fixture.workspace.clone(), clock.clone());
    let task_v1 = coordinator.submit(v1_id).await.expect("submit v1 task");
    let task_v2 = coordinator.submit(v2_id).await.expect("submit v2 task");
    assert_eq!(coordinator.start(task_v1.handle()).await.expect("start v1"), PreviewTaskOutcome::Applied);
    assert_eq!(coordinator.start(task_v2.handle()).await.expect("start v2"), PreviewTaskOutcome::Applied);

    // v2 finishes first even though v1 was submitted first.
    let v2_staged = stage_preview(&fixture.workspace, b"v2-good-movie", b"v2-good-poster");
    assert_eq!(
        coordinator.complete(task_v2.handle(), v2_staged).await.expect("complete v2"),
        PreviewTaskOutcome::Applied,
    );
    assert_eq!(
        fixture.workspace.preview_status(v2_id).await.expect("v2 playable"),
        PreviewStatus::playable(),
    );
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("v1 generating"),
        PreviewStatus::generating(),
    );
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v2_id));

    // v1 returns late: it updates only v1, never v2 or current.
    let v1_staged = stage_preview(&fixture.workspace, b"v1-good-movie", b"v1-good-poster");
    assert_eq!(
        coordinator.complete(task_v1.handle(), v1_staged).await.expect("complete v1 late"),
        PreviewTaskOutcome::Applied,
    );
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("v1 playable"),
        PreviewStatus::playable(),
    );
    assert_eq!(
        fixture.workspace.preview_status(v2_id).await.expect("v2 still playable"),
        PreviewStatus::playable(),
    );
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v2_id), "late v1 must not move current");
    assert_eq!(
        std::fs::read(fixture.workspace.revision_dir(v2_id).join("preview.mp4")).expect("v2 movie"),
        b"v2-good-movie",
    );
    assert_eq!(
        std::fs::read(fixture.workspace.revision_dir(v2_id).join("poster.jpg")).expect("v2 poster"),
        b"v2-good-poster",
    );
    assert_eq!(
        std::fs::read(fixture.workspace.revision_dir(v1_id).join("preview.mp4")).expect("v1 movie"),
        b"v1-good-movie",
    );
    let v2_timing = coordinator.timing(v2_id).await.expect("v2 timing");
    let v1_timing = coordinator.timing(v1_id).await.expect("v1 timing");
    assert_eq!(v2_timing.preview_elapsed_ms, Some(10));
    assert_eq!(v1_timing.preview_elapsed_ms, Some(30));
    assert!(v1_timing.commit_elapsed_ms.is_some());
    assert!(v2_timing.commit_elapsed_ms.is_some());

    drop(coordinator);
    let Fixture { _temp, data_dir, store, workspace, project_id } = fixture;
    let port = 41_912;
    let router = test_router(store, port);
    let version_path = |version: Uuid, suffix: &str| {
        format!("/api/projects/{project_id}/versions/{version}/{suffix}")
    };

    let v2_preview = get(&router, port, &version_path(v2_id, "preview")).await;
    assert_eq!(v2_preview.status, StatusCode::OK);
    assert_eq!(v2_preview.json()["state"], "playable");
    let v2_download = get(&router, port, &format!("{}?download=true", version_path(v2_id, "video"))).await;
    assert_eq!(v2_download.status, StatusCode::OK);
    assert_eq!(v2_download.body, b"v2-good-movie");
    assert_eq!(
        v2_download.header(header::CONTENT_DISPOSITION),
        Some("attachment; filename=\"cutline-v2.mp4\""),
    );
    let v2_poster = get(&router, port, &version_path(v2_id, "poster")).await;
    assert_eq!(v2_poster.status, StatusCode::OK);
    assert_eq!(v2_poster.body, b"v2-good-poster");
    let v1_preview = get(&router, port, &version_path(v1_id, "preview")).await;
    assert_eq!(v1_preview.json()["state"], "playable");

    let current_path = format!("/api/projects/{project_id}/current");
    let to_v1 = post_json(
        &router,
        port,
        &current_path,
        &json!({"expected_revision": v2_id, "revision": v1_id}),
    ).await;
    assert_eq!(to_v1.status, StatusCode::OK);
    assert_eq!(to_v1.json()["current"], json!(v1_id));
    assert_eq!(get(&router, port, &version_path(v2_id, "preview")).await.json()["state"], "playable");
    let to_v2 = post_json(
        &router,
        port,
        &current_path,
        &json!({"expected_revision": v1_id, "revision": v2_id}),
    ).await;
    assert_eq!(to_v2.status, StatusCode::OK);
    assert_eq!(to_v2.json()["current"], json!(v2_id));

    drop(router);
    drop(workspace);
    let reopened = Store::open(&data_dir).expect("reopen store");
    let ws = reopened.get(project_id).await.expect("workspace after reopen");
    let snapshot = ws.snapshot().await;
    assert_eq!(snapshot.current, Some(v2_id));
    assert_eq!(snapshot.revisions.len(), 2);
    assert_eq!(ws.preview_status(v1_id).await.expect("v1 restart"), PreviewStatus::playable());
    assert_eq!(ws.preview_status(v2_id).await.expect("v2 restart"), PreviewStatus::playable());
    assert_eq!(snapshot.preview_tasks.get(&v1_id).expect("v1 task").state, PreviewTaskState::Playable);
    assert_eq!(snapshot.preview_tasks.get(&v2_id).expect("v2 task").state, PreviewTaskState::Playable);
    assert_eq!(
        std::fs::read(ws.revision_dir(v2_id).join("preview.mp4")).expect("v2 movie after restart"),
        b"v2-good-movie",
    );
    assert_eq!(
        std::fs::read(ws.revision_dir(v1_id).join("preview.mp4")).expect("v1 movie after restart"),
        b"v1-good-movie",
    );
}

#[tokio::test]
async fn legacy_project_without_task_fields_loads_and_plays_existing_preview() {
    let fixture = Fixture::new("旧项目任务字段兼容").await;
    let turn = begin_turn(&fixture.workspace, "旧版本").await;
    let v1 = revision(1, None, turn.id, 75, vec![caption(5, 25, "旧版字幕")]);
    let v1_id = v1.id;
    fixture.workspace.save_revision_only(v1).await.expect("save legacy v1");
    fixture.workspace.finish(turn.id, Status::Done, None).await;

    let dir = fixture.workspace.revision_dir(v1_id);
    std::fs::create_dir_all(&dir).expect("legacy revision dir");
    std::fs::write(dir.join("preview.mp4"), b"legacy-movie").expect("legacy movie");
    std::fs::write(dir.join("poster.jpg"), b"legacy-poster").expect("legacy poster");

    // Strip every T08 field to mirror a pre-T08 project.json exactly.
    let path = fixture.workspace.dir.join("project.json");
    let mut disk: Value = serde_json::from_slice(&std::fs::read(&path).expect("read project")).expect("parse project");
    let object = disk.as_object_mut().expect("project object");
    let _ = object.remove("previews");
    let _ = object.remove("preview_tasks");
    let _ = object.remove("timings");
    assert!(disk.get("previews").is_none());
    assert!(disk.get("preview_tasks").is_none());
    assert!(disk.get("timings").is_none());
    std::fs::write(&path, serde_json::to_vec_pretty(&disk).expect("serialize legacy project")).expect("write legacy project");

    let fixture = fixture.reopen().await;
    let project = fixture.workspace.snapshot().await;
    assert!(project.previews.is_empty());
    assert!(project.preview_tasks.is_empty());
    assert!(project.timings.is_empty());
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("legacy status"),
        PreviewStatus::playable(),
    );

    // A version without preview can still be saved, switched and SRT-exported.
    let v2_id = save_revision(
        &fixture.workspace,
        2,
        Some(v1_id),
        50,
        vec![caption(5, 25, "新版字幕")],
    ).await;
    assert_eq!(
        fixture.workspace.preview_status(v2_id).await.expect("v2 saved"),
        PreviewStatus::saved(),
    );
    assert!(!fixture.workspace.revision_dir(v2_id).join("preview.mp4").exists());

    let Fixture { _temp, data_dir, store, workspace, project_id } = fixture;
    let port = 41_913;
    let router = test_router(store, port);
    let version_path = |version: Uuid, suffix: &str| {
        format!("/api/projects/{project_id}/versions/{version}/{suffix}")
    };

    // Existing preview remains playable and downloadable for the old project.
    let legacy_preview = get(&router, port, &version_path(v1_id, "preview")).await;
    assert_eq!(legacy_preview.status, StatusCode::OK);
    assert_eq!(legacy_preview.json()["state"], "playable");
    let legacy_download = get(&router, port, &format!("{}?download=true", version_path(v1_id, "video"))).await;
    assert_eq!(legacy_download.status, StatusCode::OK);
    assert_eq!(legacy_download.body, b"legacy-movie");
    assert_eq!(
        legacy_download.header(header::CONTENT_DISPOSITION),
        Some("attachment; filename=\"cutline-v1.mp4\""),
    );
    let legacy_poster = get(&router, port, &version_path(v1_id, "poster")).await;
    assert_eq!(legacy_poster.status, StatusCode::OK);
    assert_eq!(legacy_poster.body, b"legacy-poster");

    // No-preview version: SRT works while media routes stay authoritative 404s.
    let srt = get(&router, port, &version_path(v2_id, "srt")).await;
    assert_eq!(srt.status, StatusCode::OK);
    assert!(srt.text().contains("新版字幕"), "{}", srt.text());
    assert!(!srt.text().contains("旧版字幕"));
    let missing_video = get(&router, port, &version_path(v2_id, "video")).await;
    assert_eq!(missing_video.status, StatusCode::NOT_FOUND);
    assert_eq!(missing_video.json()["error"], "该版本已保存，尚未生成预览视频");
    let missing_poster = get(&router, port, &version_path(v2_id, "poster")).await;
    assert_eq!(missing_poster.status, StatusCode::NOT_FOUND);
    let v2_preview = get(&router, port, &version_path(v2_id, "preview")).await;
    assert_eq!(v2_preview.json()["state"], "saved");
    let timeline_missing = get(&router, port, &format!("/api/projects/{project_id}/timeline/version/{v2_id}")).await;
    assert_eq!(timeline_missing.status, StatusCode::NOT_FOUND);

    // Manual activation between legacy preview and no-preview versions still works.
    let current_path = format!("/api/projects/{project_id}/current");
    let to_v1 = post_json(
        &router,
        port,
        &current_path,
        &json!({"expected_revision": v2_id, "revision": v1_id}),
    ).await;
    assert_eq!(to_v1.status, StatusCode::OK);
    assert_eq!(to_v1.json()["current"], json!(v1_id));
    let legacy_after_switch = get(&router, port, &version_path(v1_id, "video")).await;
    assert_eq!(legacy_after_switch.status, StatusCode::OK);
    assert_eq!(legacy_after_switch.body, b"legacy-movie");
    assert_eq!(
        workspace.preview_status(v1_id).await.expect("legacy status still playable"),
        PreviewStatus::playable(),
    );
    assert_eq!(
        workspace.preview_status(v2_id).await.expect("v2 still saved"),
        PreviewStatus::saved(),
    );

    drop(router);
    drop(workspace);
    let reopened = Store::open(&data_dir).expect("reopen old project");
    let ws = reopened.get(project_id).await.expect("workspace");
    assert_eq!(ws.snapshot().await.current, Some(v1_id));
    assert_eq!(ws.preview_status(v1_id).await.expect("legacy restart"), PreviewStatus::playable());
    assert_eq!(ws.preview_status(v2_id).await.expect("v2 restart"), PreviewStatus::saved());
}

#[tokio::test]
async fn injected_fake_generator_runs_without_ffmpeg_and_stale_tasks_do_not_run() {
    let fixture = Fixture::new("注入假预览生成器").await;
    let turn = begin_turn(&fixture.workspace, "纯工程提交").await;
    let v1 = revision(1, None, turn.id, 75, vec![caption(5, 25, "字幕")]);
    let v1_id = v1.id;
    let clock = Arc::new(StepClock::new(200_000, 10));
    let coordinator =
        PreviewTaskCoordinator::with_clock(fixture.workspace.clone(), clock.clone());

    let commit_ms = coordinator.commit_revision_only(v1).await.expect("commit without preview");
    fixture.workspace.finish(turn.id, Status::Done, None).await;
    assert!(coordinator.timing(v1_id).await.expect("timing").commit_elapsed_ms.is_some());
    assert_eq!(commit_ms, 10);
    assert!(!fixture.workspace.revision_dir(v1_id).exists(), "pure commit must not render files");

    let task = coordinator.submit(v1_id).await.expect("submit v1");
    let calls = Arc::new(AtomicUsize::new(0));
    let generator_calls = calls.clone();
    let generator_workspace = fixture.workspace.clone();
    let outcome = coordinator
        .run_task(task.handle(), move |handle| {
            assert_eq!(handle.revision_id, v1_id);
            let calls = generator_calls.clone();
            let workspace = generator_workspace.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(stage_preview(&workspace, b"fake-generator-movie", b"fake-generator-poster"))
            }
        })
        .await
        .expect("run injected generator");
    assert_eq!(outcome, PreviewTaskOutcome::Applied);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read(fixture.workspace.revision_dir(v1_id).join("preview.mp4")).expect("fake movie"),
        b"fake-generator-movie",
    );
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("playable"),
        PreviewStatus::playable(),
    );

    // A stale task must not invoke the generator at all.
    let stale_calls = calls.clone();
    let stale = coordinator
        .run_task(task.handle(), move |_| {
            let calls = stale_calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(PreviewError::new("must_not_run", "过期任务不应启动生成"))
            }
        })
        .await
        .expect("stale run outcome");
    assert_eq!(stale, PreviewTaskOutcome::Stale);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Injected generator failures are recorded as Failed without removing the version.
    let t2 = begin_turn(&fixture.workspace, "第二版").await;
    let v2 = revision(2, Some(v1_id), t2.id, 75, vec![]);
    let v2_id = v2.id;
    coordinator.commit_revision_only(v2).await.expect("commit v2 without preview");
    fixture.workspace.finish(t2.id, Status::Done, None).await;
    let task_v2 = coordinator.submit(v2_id).await.expect("submit v2");
    let outcome = coordinator
        .run_task(task_v2.handle(), |_handle| async move {
            Err(PreviewError::new("local_generation_failed", "模拟局部预览失败"))
        })
        .await
        .expect("run failing generator");
    assert_eq!(outcome, PreviewTaskOutcome::Applied);
    let failed = coordinator.task(v2_id).await.expect("v2 failed task");
    assert_eq!(failed.state, PreviewTaskState::Failed);
    assert_eq!(failed.error.as_ref().map(|e| e.code.as_str()), Some("local_generation_failed"));
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.current, Some(v2_id));
    assert_eq!(snapshot.revisions.len(), 2);
    assert_eq!(
        fixture.workspace.preview_status(v2_id).await.expect("v2 failed"),
        PreviewStatus::failed(PreviewError::new("local_generation_failed", "模拟局部预览失败")),
    );
    assert!(!fixture.workspace.revision_dir(v2_id).join("preview.mp4").exists());
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("v1 still playable"),
        PreviewStatus::playable(),
    );
}

#[tokio::test]
async fn commit_and_preview_timings_are_independent_measured_and_persisted() {
    let mut fixture = Fixture::new("提交预览分别计时").await;
    let turn = begin_turn(&fixture.workspace, "计时 v1").await;
    let v1 = revision(1, None, turn.id, 75, vec![]);
    let v1_id = v1.id;
    let clock = Arc::new(ScriptedClock::new(&[
        1_000, 1_037, // commit_revision_only: 37ms commit, no preview work
        5_000, // submit created_at
        5_050, // start started_at
        5_400, // complete finished_at => 350ms preview
        9_000, 9_011, // v2 commit independently: 11ms
    ]));
    let coordinator =
        PreviewTaskCoordinator::with_clock(fixture.workspace.clone(), clock.clone());

    let commit_ms = coordinator.commit_revision_only(v1).await.expect("timed commit");
    assert_eq!(commit_ms, 37);
    fixture.workspace.finish(turn.id, Status::Done, None).await;
    let after_commit = coordinator.timing(v1_id).await.expect("timing after commit");
    assert_eq!(after_commit.commit_elapsed_ms, Some(37));
    assert_eq!(after_commit.preview_elapsed_ms, None);
    assert!(coordinator.task(v1_id).await.is_none());
    assert_eq!(fixture.workspace.preview_status(v1_id).await.expect("saved"), PreviewStatus::saved());

    let task = coordinator.submit(v1_id).await.expect("submit");
    assert_eq!(task.created_at_ms, 5_000);
    assert_eq!(coordinator.timing(v1_id).await.expect("timing pending").preview_elapsed_ms, None);
    assert_eq!(
        coordinator.start(task.handle()).await.expect("start"),
        PreviewTaskOutcome::Applied,
    );
    let generating = coordinator.task(v1_id).await.expect("generating task");
    assert_eq!(generating.started_at_ms, Some(5_050));
    assert_eq!(generating.preview_elapsed_ms, None);
    let pending_timing = coordinator.timing(v1_id).await.expect("timing generating");
    assert_eq!(pending_timing.commit_elapsed_ms, Some(37));
    assert_eq!(pending_timing.preview_elapsed_ms, None);

    let staged = stage_preview(&fixture.workspace, b"timed-movie", b"timed-poster");
    assert_eq!(
        coordinator.complete(generating.handle(), staged).await.expect("complete"),
        PreviewTaskOutcome::Applied,
    );
    let playable = coordinator.task(v1_id).await.expect("playable task");
    assert_eq!(playable.finished_at_ms, Some(5_400));
    assert_eq!(playable.preview_elapsed_ms, Some(350));
    let timing = coordinator.timing(v1_id).await.expect("timing final");
    assert_eq!(timing.commit_elapsed_ms, Some(37));
    assert_eq!(timing.preview_elapsed_ms, Some(350));

    let disk: Value = serde_json::from_slice(
        &std::fs::read(fixture.workspace.dir.join("project.json")).expect("read project.json"),
    ).expect("parse project.json");
    let key = v1_id.to_string();
    assert_eq!(disk["timings"][key.as_str()]["commit_elapsed_ms"], 37);
    assert_eq!(disk["timings"][key.as_str()]["preview_elapsed_ms"], 350);
    assert_eq!(disk["preview_tasks"][key.as_str()]["created_at_ms"], 5_000);
    assert_eq!(disk["preview_tasks"][key.as_str()]["started_at_ms"], 5_050);
    assert_eq!(disk["preview_tasks"][key.as_str()]["finished_at_ms"], 5_400);
    assert_eq!(disk["preview_tasks"][key.as_str()]["preview_elapsed_ms"], 350);

    drop(coordinator);
    fixture = fixture.reopen().await;
    let reopened = fixture.workspace.snapshot().await;
    let timing = reopened.timings.get(&v1_id).expect("persisted timing");
    assert_eq!(timing.commit_elapsed_ms, Some(37));
    assert_eq!(timing.preview_elapsed_ms, Some(350));
    let task = reopened.preview_tasks.get(&v1_id).expect("persisted task");
    assert_eq!(task.generation, 1);
    assert_eq!(task.state, PreviewTaskState::Playable);
    assert_eq!(task.preview_elapsed_ms, Some(350));

    // A later commit for another revision has its own commit timing and leaves
    // v1's commit/preview timings untouched.
    let coordinator =
        PreviewTaskCoordinator::with_clock(fixture.workspace.clone(), clock.clone());
    let turn2 = begin_turn(&fixture.workspace, "计时 v2").await;
    let v2 = revision(2, Some(v1_id), turn2.id, 50, vec![]);
    let v2_id = v2.id;
    let commit_v2_ms = coordinator.commit_revision_only(v2).await.expect("timed commit v2");
    fixture.workspace.finish(turn2.id, Status::Done, None).await;
    assert_eq!(commit_v2_ms, 11);
    let timing_v2 = coordinator.timing(v2_id).await.expect("v2 timing");
    assert_eq!(timing_v2.commit_elapsed_ms, Some(11));
    assert_eq!(timing_v2.preview_elapsed_ms, None);
    let timing_v1 = coordinator.timing(v1_id).await.expect("v1 timing unchanged");
    assert_eq!(timing_v1.commit_elapsed_ms, Some(37));
    assert_eq!(timing_v1.preview_elapsed_ms, Some(350));
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v2_id));
    assert_eq!(fixture.workspace.preview_status(v1_id).await.expect("v1 playable"), PreviewStatus::playable());
    assert_eq!(fixture.workspace.preview_status(v2_id).await.expect("v2 saved"), PreviewStatus::saved());
}

#[tokio::test]
async fn manual_activation_and_no_preview_saves_coexist_with_bound_tasks() {
    let fixture = Fixture::new("手动操作与任务共存").await;
    let v1_id = save_revision(
        &fixture.workspace,
        1,
        None,
        75,
        vec![caption(5, 25, "v1 字幕")],
    ).await;
    let v2_id = save_revision(
        &fixture.workspace,
        2,
        Some(v1_id),
        75,
        vec![caption(5, 25, "v2 字幕")],
    ).await;
    let clock = Arc::new(StepClock::new(300_000, 20));
    let coordinator =
        PreviewTaskCoordinator::with_clock(fixture.workspace.clone(), clock.clone());

    let task_v1 = coordinator.submit(v1_id).await.expect("submit v1");
    assert_eq!(coordinator.start(task_v1.handle()).await.expect("start v1"), PreviewTaskOutcome::Applied);

    let Fixture { _temp, data_dir, store, workspace, project_id } = fixture;
    let port = 41_914;
    let router = test_router(store, port);
    let current_path = format!("/api/projects/{project_id}/current");

    // Manual activation while v1 is generating does not disturb the task binding.
    let to_v1 = post_json(
        &router,
        port,
        &current_path,
        &json!({"expected_revision": v2_id, "revision": v1_id}),
    ).await;
    assert_eq!(to_v1.status, StatusCode::OK);
    assert_eq!(to_v1.json()["current"], json!(v1_id));
    assert_eq!(coordinator.task(v1_id).await.expect("v1 task").state, PreviewTaskState::Generating);

    // Save a third version without preview while v1 still generates.
    let v3_turn = begin_turn(&workspace, "手动保存 v3").await;
    let v3 = revision(3, Some(v1_id), v3_turn.id, 75, vec![caption(5, 25, "v3 字幕")]);
    let v3_id = v3.id;
    workspace.save_revision_only(v3).await.expect("save v3 without preview");
    workspace.finish(v3_turn.id, Status::Done, None).await;
    assert_eq!(workspace.snapshot().await.current, Some(v3_id));
    assert_eq!(coordinator.task(v1_id).await.expect("v1 still generating").state, PreviewTaskState::Generating);
    assert_eq!(workspace.preview_status(v3_id).await.expect("v3 saved"), PreviewStatus::saved());

    // Completing the older bound task only updates v1, not current/v2/v3.
    let staged = stage_preview(&workspace, b"v1-after-manual-movie", b"v1-after-manual-poster");
    assert_eq!(
        coordinator.complete(task_v1.handle(), staged).await.expect("complete v1"),
        PreviewTaskOutcome::Applied,
    );
    assert_eq!(workspace.snapshot().await.current, Some(v3_id));
    assert_eq!(workspace.preview_status(v1_id).await.expect("v1 playable"), PreviewStatus::playable());
    assert_eq!(workspace.preview_status(v2_id).await.expect("v2 saved"), PreviewStatus::saved());
    assert_eq!(workspace.preview_status(v3_id).await.expect("v3 saved"), PreviewStatus::saved());
    assert!(!workspace.revision_dir(v2_id).exists());
    assert!(!workspace.revision_dir(v3_id).exists());

    let version_path = |version: Uuid, suffix: &str| {
        format!("/api/projects/{project_id}/versions/{version}/{suffix}")
    };
    // Manual switch to no-preview v2 keeps v1's preview downloadable and v2's SRT readable.
    let to_v2_again = post_json(
        &router,
        port,
        &current_path,
        &json!({"expected_revision": v3_id, "revision": v2_id}),
    ).await;
    assert_eq!(to_v2_again.status, StatusCode::OK);
    let v1_video = get(&router, port, &version_path(v1_id, "video")).await;
    assert_eq!(v1_video.status, StatusCode::OK);
    assert_eq!(v1_video.body, b"v1-after-manual-movie");
    let v2_video = get(&router, port, &version_path(v2_id, "video")).await;
    assert_eq!(v2_video.status, StatusCode::NOT_FOUND);
    assert_eq!(v2_video.json()["error"], "该版本已保存，尚未生成预览视频");
    let v2_srt = get(&router, port, &version_path(v2_id, "srt")).await;
    assert_eq!(v2_srt.status, StatusCode::OK);
    assert!(v2_srt.text().contains("v2 字幕"));

    drop(coordinator);
    drop(router);
    drop(workspace);
    let reopened = Store::open(&data_dir).expect("reopen store");
    let ws = reopened.get(project_id).await.expect("workspace");
    assert_eq!(ws.snapshot().await.current, Some(v2_id));
    assert_eq!(ws.preview_status(v1_id).await.expect("v1 restart"), PreviewStatus::playable());
    assert_eq!(ws.preview_status(v2_id).await.expect("v2 restart"), PreviewStatus::saved());
    assert_eq!(ws.preview_status(v3_id).await.expect("v3 restart"), PreviewStatus::saved());
    assert_eq!(ws.snapshot().await.revisions.len(), 3);
}

#[tokio::test]
async fn completion_missing_output_marks_failed_and_allows_retry() {
    let fixture = Fixture::new("完成阶段缺产物可重试").await;
    let v1_id = save_revision(&fixture.workspace, 1, None, 75, vec![]).await;
    let clock = Arc::new(StepClock::new(400_000, 25));
    let coordinator =
        PreviewTaskCoordinator::with_clock(fixture.workspace.clone(), clock.clone());
    let task = coordinator.submit(v1_id).await.expect("submit");

    let workspace = fixture.workspace.clone();
    let result = coordinator
        .run_task(task.handle(), move |_handle| {
            let workspace = workspace.clone();
            async move {
                Ok::<_, PreviewError>(stage_files(&workspace, &[("poster.jpg", b"only-poster")]))
            }
        })
        .await;
    assert!(result.is_err(), "missing preview.mp4 must fail the task");
    let failed = coordinator.task(v1_id).await.expect("failed task");
    assert_eq!(failed.state, PreviewTaskState::Failed);
    let error = failed.error.clone().expect("structured failure");
    assert_eq!(error.code, "preview_output_missing");
    assert!(error.message.contains("preview.mp4"), "{}", error.message);
    assert_eq!(failed.finished_at_ms, Some(400_050));
    assert_eq!(failed.preview_elapsed_ms, Some(25));
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("failed status"),
        PreviewStatus::failed(error.clone()),
    );
    let timing = coordinator.timing(v1_id).await.expect("failed timing");
    assert_eq!(timing.preview_elapsed_ms, Some(25));
    assert!(timing.commit_elapsed_ms.is_some());
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1_id));
    assert!(!fixture.workspace.revision_dir(v1_id).exists());

    let retry = coordinator.retry(v1_id).await.expect("retry after completion failure");
    assert_eq!(retry.generation, 2);
    assert_eq!(retry.state, PreviewTaskState::Pending);
    assert_eq!(coordinator.timing(v1_id).await.expect("pending timing").preview_elapsed_ms, None);
    assert_eq!(
        coordinator.start(retry.handle()).await.expect("start retry"),
        PreviewTaskOutcome::Applied,
    );
    let staged = stage_preview(&fixture.workspace, b"recovered-movie", b"recovered-poster");
    assert_eq!(
        coordinator.complete(retry.handle(), staged).await.expect("complete retry"),
        PreviewTaskOutcome::Applied,
    );
    let playable = coordinator.task(v1_id).await.expect("playable");
    assert_eq!(playable.state, PreviewTaskState::Playable);
    assert_eq!(playable.generation, 2);
    assert_eq!(playable.preview_elapsed_ms, Some(25));
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("playable status"),
        PreviewStatus::playable(),
    );
    assert_eq!(
        std::fs::read(fixture.workspace.revision_dir(v1_id).join("preview.mp4")).expect("movie"),
        b"recovered-movie",
    );
}

#[tokio::test]
async fn completion_install_error_preserves_old_directory_and_allows_retry() {
    let fixture = Fixture::new("安装失败完整回滚旧目录").await;
    let v1_id = save_revision(&fixture.workspace, 1, None, 75, vec![]).await;
    let dir = fixture.workspace.revision_dir(v1_id);
    std::fs::create_dir_all(&dir).expect("old revision dir");
    std::fs::write(dir.join("preview.mp4"), b"old-preview").expect("old preview");
    std::fs::write(dir.join("poster.jpg"), b"old-poster").expect("old poster");
    std::fs::write(dir.join("a.bin"), b"old-a").expect("old a");
    std::fs::write(dir.join("c.bin"), b"old-c").expect("old c");
    std::fs::write(dir.join("transcript.json"), b"transcript-sentinel").expect("transcript");
    std::fs::write(dir.join("unrelated.bin"), b"unrelated-sentinel").expect("unrelated");
    std::fs::create_dir_all(dir.join("blocked.bin")).expect("blocked dir");
    std::fs::write(dir.join("blocked.bin").join("keep"), b"old-dir-entry").expect("blocked keep");

    let clock = Arc::new(StepClock::new(410_000, 25));
    let coordinator =
        PreviewTaskCoordinator::with_clock(fixture.workspace.clone(), clock.clone());
    let task = coordinator.submit(v1_id).await.expect("submit");
    assert_eq!(
        coordinator.start(task.handle()).await.expect("start"),
        PreviewTaskOutcome::Applied,
    );
    let staged = stage_files(
        &fixture.workspace,
        &[
            ("preview.mp4", b"new-preview"),
            ("poster.jpg", b"new-poster"),
            ("a.bin", b"new-a"),
            ("blocked.bin", b"new-blocked"),
            ("c.bin", b"new-c"),
        ],
    );
    assert!(coordinator.complete(task.handle(), staged).await.is_err());
    let failed = coordinator.task(v1_id).await.expect("failed task");
    assert_eq!(failed.state, PreviewTaskState::Failed);
    let error = failed.error.clone().expect("failure reason");
    assert_eq!(error.code, "preview_install_failed");
    assert!(error.message.contains("blocked.bin"), "{}", error.message);
    assert_eq!(failed.finished_at_ms, Some(410_050));
    assert_eq!(failed.preview_elapsed_ms, Some(25));
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("failed status"),
        PreviewStatus::failed(error),
    );
    let timing = coordinator.timing(v1_id).await.expect("failed timing");
    assert_eq!(timing.preview_elapsed_ms, Some(25));
    assert!(timing.commit_elapsed_ms.is_some());
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1_id));
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);

    // Every old file and directory target is unchanged after the failed install.
    assert_eq!(std::fs::read(dir.join("preview.mp4")).expect("old preview"), b"old-preview");
    assert_eq!(std::fs::read(dir.join("poster.jpg")).expect("old poster"), b"old-poster");
    assert_eq!(std::fs::read(dir.join("a.bin")).expect("old a"), b"old-a");
    assert_eq!(std::fs::read(dir.join("c.bin")).expect("old c"), b"old-c");
    assert_eq!(std::fs::read(dir.join("transcript.json")).expect("transcript"), b"transcript-sentinel");
    assert_eq!(std::fs::read(dir.join("unrelated.bin")).expect("unrelated"), b"unrelated-sentinel");
    assert!(dir.join("blocked.bin").is_dir());
    assert_eq!(std::fs::read(dir.join("blocked.bin").join("keep")).expect("dir sentinel"), b"old-dir-entry");

    let retry = coordinator.retry(v1_id).await.expect("retry after install failure");
    assert_eq!(retry.generation, 2);
    assert_eq!(coordinator.timing(v1_id).await.expect("retry timing").preview_elapsed_ms, None);
    std::fs::remove_dir_all(dir.join("blocked.bin")).expect("resolve directory conflict");
    assert_eq!(
        coordinator.start(retry.handle()).await.expect("start retry"),
        PreviewTaskOutcome::Applied,
    );
    let retry_staged = stage_files(
        &fixture.workspace,
        &[
            ("preview.mp4", b"new-preview-2"),
            ("poster.jpg", b"new-poster-2"),
            ("blocked.bin", b"new-blocked-2"),
        ],
    );
    assert_eq!(
        coordinator.complete(retry.handle(), retry_staged).await.expect("complete retry"),
        PreviewTaskOutcome::Applied,
    );
    assert_eq!(coordinator.task(v1_id).await.expect("playable").state, PreviewTaskState::Playable);
    assert_eq!(std::fs::read(dir.join("preview.mp4")).expect("new preview"), b"new-preview-2");
    assert_eq!(std::fs::read(dir.join("poster.jpg")).expect("new poster"), b"new-poster-2");
    assert_eq!(std::fs::read(dir.join("blocked.bin")).expect("new blocked"), b"new-blocked-2");
    assert_eq!(std::fs::read(dir.join("transcript.json")).expect("transcript kept"), b"transcript-sentinel");
    assert_eq!(std::fs::read(dir.join("unrelated.bin")).expect("unrelated kept"), b"unrelated-sentinel");
    assert_eq!(std::fs::read(dir.join("a.bin")).expect("old a kept"), b"old-a");
}

#[tokio::test]
async fn existing_directory_multifile_install_preserves_unrelated_files() {
    let fixture = Fixture::new("多文件安装保留无关文件").await;
    let v1_id = save_revision(&fixture.workspace, 1, None, 75, vec![]).await;
    let dir = fixture.workspace.revision_dir(v1_id);
    std::fs::create_dir_all(&dir).expect("old revision dir");
    std::fs::write(dir.join("preview.mp4"), b"old-movie").expect("old movie");
    std::fs::write(dir.join("poster.jpg"), b"old-poster").expect("old poster");
    std::fs::write(dir.join("transcript.json"), b"transcript-sentinel").expect("transcript");
    std::fs::write(dir.join("unrelated.bin"), b"unrelated-sentinel").expect("unrelated");
    let coordinator = PreviewTaskCoordinator::with_clock(
        fixture.workspace.clone(),
        Arc::new(StepClock::new(460_000, 10)),
    );
    let task = coordinator.submit(v1_id).await.expect("submit");
    coordinator.start(task.handle()).await.expect("start");
    let staged = stage_files(
        &fixture.workspace,
        &[
            ("preview.mp4", b"new-movie"),
            ("poster.jpg", b"new-poster"),
            ("original.m4a", b"new-original"),
        ],
    );
    assert_eq!(
        coordinator.complete(task.handle(), staged).await.expect("complete"),
        PreviewTaskOutcome::Applied,
    );
    assert_eq!(std::fs::read(dir.join("preview.mp4")).expect("movie"), b"new-movie");
    assert_eq!(std::fs::read(dir.join("poster.jpg")).expect("poster"), b"new-poster");
    assert_eq!(std::fs::read(dir.join("original.m4a")).expect("original"), b"new-original");
    assert_eq!(std::fs::read(dir.join("transcript.json")).expect("transcript"), b"transcript-sentinel");
    assert_eq!(std::fs::read(dir.join("unrelated.bin")).expect("unrelated"), b"unrelated-sentinel");
}

#[tokio::test]
async fn run_task_generator_panic_marks_failed_and_allows_retry() {
    let fixture = Fixture::new("生成器 panic 可重试").await;
    let v1_id = save_revision(&fixture.workspace, 1, None, 75, vec![]).await;
    let clock = Arc::new(StepClock::new(430_000, 25));
    let coordinator =
        PreviewTaskCoordinator::with_clock(fixture.workspace.clone(), clock.clone());
    let task = coordinator.submit(v1_id).await.expect("submit");
    let result = coordinator
        .run_task(task.handle(), |_handle| async {
            panic!("generator exploded");
            #[allow(unreachable_code)]
            Ok::<tempfile::TempDir, PreviewError>(tempfile::tempdir().expect("unreachable"))
        })
        .await;
    assert!(result.is_err(), "generator panic must return an error");
    let failed = coordinator.task(v1_id).await.expect("failed task");
    assert_eq!(failed.state, PreviewTaskState::Failed);
    let error = failed.error.clone().expect("structured failure");
    assert_eq!(error.code, "preview_generator_panicked");
    assert!(error.message.contains("generator exploded"), "{}", error.message);
    assert_eq!(failed.finished_at_ms, Some(430_050));
    assert_eq!(failed.preview_elapsed_ms, Some(25));
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("failed status"),
        PreviewStatus::failed(error),
    );
    let timing = coordinator.timing(v1_id).await.expect("failed timing");
    assert_eq!(timing.preview_elapsed_ms, Some(25));
    assert!(timing.commit_elapsed_ms.is_some());
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1_id));
    assert!(!fixture.workspace.revision_dir(v1_id).exists());

    let retry = coordinator.retry(v1_id).await.expect("retry after panic");
    assert_eq!(retry.generation, 2);
    assert_eq!(coordinator.timing(v1_id).await.expect("retry timing").preview_elapsed_ms, None);
    coordinator.start(retry.handle()).await.expect("start retry");
    let staged = stage_preview(&fixture.workspace, b"after-panic-movie", b"after-panic-poster");
    assert_eq!(
        coordinator.complete(retry.handle(), staged).await.expect("complete retry"),
        PreviewTaskOutcome::Applied,
    );
    assert_eq!(coordinator.task(v1_id).await.expect("playable").state, PreviewTaskState::Playable);
    assert_eq!(
        std::fs::read(fixture.workspace.revision_dir(v1_id).join("preview.mp4")).expect("movie"),
        b"after-panic-movie",
    );
}

#[tokio::test]
async fn stale_completion_error_does_not_overwrite_newer_task() {
    let fixture = Fixture::new("过期任务错误不影响新任务").await;
    let v1_id = save_revision(&fixture.workspace, 1, None, 75, vec![]).await;
    let coordinator = PreviewTaskCoordinator::with_clock(
        fixture.workspace.clone(),
        Arc::new(StepClock::new(450_000, 10)),
    );
    let first = coordinator.submit(v1_id).await.expect("submit first");
    coordinator.start(first.handle()).await.expect("start first");
    coordinator
        .fail(first.handle(), PreviewError::new("first_fail", "first failed"))
        .await
        .expect("fail first");
    let second = coordinator.retry(v1_id).await.expect("retry second");
    assert_eq!(second.generation, 2);

    // Stale handle with a missing-output stage must not fail the new Pending task.
    let missing = stage_files(&fixture.workspace, &[("poster.jpg", b"only-poster")]);
    assert_eq!(
        coordinator.complete(first.handle(), missing).await.expect("stale completion"),
        PreviewTaskOutcome::Stale,
    );
    assert_eq!(coordinator.task(v1_id).await.expect("second task").state, PreviewTaskState::Pending);
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("still pending"),
        PreviewStatus::pending(),
    );
    assert_eq!(coordinator.timing(v1_id).await.expect("timing cleared").preview_elapsed_ms, None);

    // Even while the new task is Generating, stale install errors are inert.
    coordinator.start(second.handle()).await.expect("start second");
    let conflicting = stage_files(
        &fixture.workspace,
        &[("preview.mp4", b"new-movie"), ("poster.jpg", b"new-poster")],
    );
    assert_eq!(
        coordinator.complete(first.handle(), conflicting).await.expect("stale completion"),
        PreviewTaskOutcome::Stale,
    );
    let current = coordinator.task(v1_id).await.expect("second task current");
    assert_eq!(current.task_id, second.task_id);
    assert_eq!(current.state, PreviewTaskState::Generating);
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("still generating"),
        PreviewStatus::generating(),
    );
    assert!(!fixture.workspace.revision_dir(v1_id).exists());
}

#[tokio::test]
async fn retry_and_pending_failure_clear_previous_preview_timing() {
    let fixture = Fixture::new("重试与待处理失败清空旧预览耗时").await;
    let v1_id = save_revision(&fixture.workspace, 1, None, 75, vec![]).await;
    let coordinator = PreviewTaskCoordinator::with_clock(
        fixture.workspace.clone(),
        Arc::new(StepClock::new(420_000, 40)),
    );
    let first = coordinator.submit(v1_id).await.expect("submit first");
    coordinator.start(first.handle()).await.expect("start first");
    coordinator
        .fail(first.handle(), PreviewError::new("first_fail", "first failed"))
        .await
        .expect("fail first");
    let timing = coordinator.timing(v1_id).await.expect("timing after first failure");
    assert_eq!(timing.preview_elapsed_ms, Some(40));
    let commit_ms = timing.commit_elapsed_ms.expect("commit timing kept");
    assert!(commit_ms == 0 || commit_ms > 0);

    let retry = coordinator.retry(v1_id).await.expect("retry pending");
    assert_eq!(retry.generation, 2);
    assert_eq!(retry.preview_elapsed_ms, None);
    let pending_timing = coordinator.timing(v1_id).await.expect("timing while retry pending");
    assert_eq!(pending_timing.preview_elapsed_ms, None);
    assert_eq!(pending_timing.commit_elapsed_ms, Some(commit_ms));

    // Failing a Pending task records no preview duration and must not resurrect
    // the previous attempt's timing.
    assert_eq!(
        coordinator
            .fail(retry.handle(), PreviewError::new("never_started", "failed before start"))
            .await
            .expect("fail pending"),
        PreviewTaskOutcome::Applied,
    );
    let failed = coordinator.task(v1_id).await.expect("failed pending task");
    assert_eq!(failed.state, PreviewTaskState::Failed);
    assert_eq!(failed.finished_at_ms, Some(420_160));
    assert_eq!(failed.preview_elapsed_ms, None);
    let failed_timing = coordinator.timing(v1_id).await.expect("timing after pending failure");
    assert_eq!(failed_timing.preview_elapsed_ms, None);
    assert_eq!(failed_timing.commit_elapsed_ms, Some(commit_ms));

    // A later failed attempt records its own value, and a direct submit clears it.
    let third = coordinator.retry(v1_id).await.expect("retry third");
    assert_eq!(third.generation, 3);
    coordinator.start(third.handle()).await.expect("start third");
    coordinator
        .fail(third.handle(), PreviewError::new("third_fail", "third failed"))
        .await
        .expect("fail third");
    assert_eq!(
        coordinator.timing(v1_id).await.expect("third timing").preview_elapsed_ms,
        Some(40),
    );
    let fourth = coordinator.submit(v1_id).await.expect("submit after failure clears timing");
    assert_eq!(fourth.generation, 4);
    assert_eq!(fourth.preview_elapsed_ms, None);
    let submitted_timing = coordinator.timing(v1_id).await.expect("timing after submit");
    assert_eq!(submitted_timing.preview_elapsed_ms, None);
    assert_eq!(submitted_timing.commit_elapsed_ms, Some(commit_ms));
}

#[tokio::test]
async fn missing_playable_preview_can_be_retried_and_recovered() {
    let fixture = Fixture::new("缺失可播放文件可重试").await;
    let v1_id = save_revision(&fixture.workspace, 1, None, 75, vec![]).await;
    let coordinator = PreviewTaskCoordinator::with_clock(
        fixture.workspace.clone(),
        Arc::new(StepClock::new(440_000, 30)),
    );
    let task = coordinator.submit(v1_id).await.expect("submit");
    coordinator.start(task.handle()).await.expect("start");
    let staged = stage_preview(&fixture.workspace, b"first-movie", b"first-poster");
    coordinator.complete(task.handle(), staged).await.expect("complete first");
    let old_commit = coordinator.timing(v1_id).await.expect("timing").commit_elapsed_ms;
    assert_eq!(coordinator.timing(v1_id).await.expect("timing").preview_elapsed_ms, Some(30));

    std::fs::remove_file(fixture.workspace.revision_dir(v1_id).join("preview.mp4")).expect("remove preview");
    let missing = fixture.workspace.preview_status(v1_id).await.expect("missing status");
    assert_eq!(missing.state, PreviewState::Failed);
    assert_eq!(missing.error.as_ref().map(|e| e.code.as_str()), Some("preview_missing"));
    assert_eq!(coordinator.task(v1_id).await.expect("stored task").state, PreviewTaskState::Playable);

    let retry = coordinator.retry(v1_id).await.expect("retry missing playable file");
    assert_eq!(retry.generation, 2);
    assert_eq!(retry.state, PreviewTaskState::Pending);
    assert_eq!(coordinator.timing(v1_id).await.expect("retry timing").preview_elapsed_ms, None);
    assert_eq!(coordinator.timing(v1_id).await.expect("retry timing").commit_elapsed_ms, old_commit);
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("pending after retry"),
        PreviewStatus::pending(),
    );
    coordinator.start(retry.handle()).await.expect("start retry");
    let repaired = stage_preview(&fixture.workspace, b"repaired-movie", b"repaired-poster");
    assert_eq!(
        coordinator.complete(retry.handle(), repaired).await.expect("complete repair"),
        PreviewTaskOutcome::Applied,
    );
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("repaired status"),
        PreviewStatus::playable(),
    );
    assert_eq!(
        std::fs::read(fixture.workspace.revision_dir(v1_id).join("preview.mp4")).expect("repaired movie"),
        b"repaired-movie",
    );
    assert_eq!(coordinator.timing(v1_id).await.expect("repaired timing").preview_elapsed_ms, Some(30));

    // submit() remains a valid recovery path when a Playable file disappears again.
    std::fs::remove_file(fixture.workspace.revision_dir(v1_id).join("preview.mp4")).expect("remove preview again");
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("missing again").state,
        PreviewState::Failed,
    );
    let submitted = coordinator.submit(v1_id).await.expect("submit recovery");
    assert_eq!(submitted.generation, 3);
    assert_eq!(coordinator.timing(v1_id).await.expect("submit timing").preview_elapsed_ms, None);
    coordinator.start(submitted.handle()).await.expect("start submit recovery");
    let submitted_stage = stage_preview(&fixture.workspace, b"submit-recovered-movie", b"submit-poster");
    assert_eq!(
        coordinator.complete(submitted.handle(), submitted_stage).await.expect("complete submit recovery"),
        PreviewTaskOutcome::Applied,
    );
    assert_eq!(
        std::fs::read(fixture.workspace.revision_dir(v1_id).join("preview.mp4")).expect("submit movie"),
        b"submit-recovered-movie",
    );
}
