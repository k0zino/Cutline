//! T08-A: revisions can be saved, read, switched and exported without an MP4 preview.
//! Preview lifecycle records are keyed by immutable revision id so T08-B can attach
//! generation tasks and reject late results without changing the version identity.

use std::{path::PathBuf, sync::Arc};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use cutline::{
    agent::Provider,
    api,
    media::{EngineStatus, Engines},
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
    body: Vec<u8>,
}

impl TestResponse {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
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
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read response body")
        .to_vec();
    TestResponse { status, body }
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

fn stage_preview(workspace: &Workspace, movie: &[u8], poster: &[u8]) -> tempfile::TempDir {
    let revisions_dir = workspace.dir.join("revisions");
    std::fs::create_dir_all(&revisions_dir).expect("revisions dir");
    let staged = tempfile::Builder::new()
        .prefix(".render-test-")
        .tempdir_in(&revisions_dir)
        .expect("staged preview dir");
    std::fs::write(staged.path().join("preview.mp4"), movie).expect("write staged movie");
    std::fs::write(staged.path().join("poster.jpg"), poster).expect("write staged poster");
    staged
}

#[tokio::test]
async fn saves_version_without_mp4_and_reports_saved_without_encoding() {
    let fixture = Fixture::new("无预览保存").await;
    let turn = begin_turn(&fixture.workspace, "保存第一版").await;
    let v1 = revision(1, None, turn.id, 75, vec![caption(5, 25, "第一版字幕")]);
    let v1_id = v1.id;

    // Pure project persistence: no engine/FFmpeg call is involved on this path.
    fixture.workspace.save_revision_only(v1).await.expect("save revision without preview");
    fixture.workspace.finish(turn.id, Status::Done, None).await;

    let project = fixture.workspace.snapshot().await;
    assert_eq!(project.current, Some(v1_id));
    assert_eq!(project.revisions.len(), 1);
    assert_eq!(project.revisions[0].id, v1_id);
    assert_eq!(project.turns.last().expect("turn").revision, Some(v1_id));
    assert!(matches!(project.turns.last().expect("turn").status, Status::Done));
    assert_eq!(project.previews.get(&v1_id), Some(&PreviewStatus::saved()));
    assert_eq!(fixture.workspace.preview_status(v1_id).await.expect("status"), PreviewStatus::saved());

    let revision_dir = fixture.workspace.revision_dir(v1_id);
    assert!(!revision_dir.join("preview.mp4").exists());
    assert!(!revision_dir.exists(), "saving without preview must not stage render files");

    let disk: Value = serde_json::from_slice(
        &std::fs::read(fixture.workspace.dir.join("project.json")).expect("read project.json"),
    )
    .expect("parse project.json");
    let key = v1_id.to_string();
    assert_eq!(disk["previews"][key.as_str()]["state"], "saved");
}

#[tokio::test]
async fn preview_failure_keeps_version_current_and_turns_across_restart() {
    let mut fixture = Fixture::new("预览失败保留版本").await;
    let turn1 = begin_turn(&fixture.workspace, "第一版").await;
    let v1 = revision(1, None, turn1.id, 75, vec![caption(5, 25, "第一版")]);
    let v1_id = v1.id;
    fixture.workspace.save_revision_only(v1).await.expect("save v1");
    fixture.workspace.finish(turn1.id, Status::Done, None).await;

    assert_eq!(fixture.workspace.preview_status(v1_id).await.expect("status").state, PreviewState::Saved);
    fixture.workspace.set_preview_state(v1_id, PreviewState::Pending).await.expect("pending");
    assert_eq!(fixture.workspace.preview_status(v1_id).await.expect("status").state, PreviewState::Pending);
    fixture.workspace.set_preview_state(v1_id, PreviewState::Generating).await.expect("generating");
    assert_eq!(fixture.workspace.preview_status(v1_id).await.expect("status").state, PreviewState::Generating);

    let failure = PreviewError::new("ffmpeg_exit", "FFmpeg 编码失败");
    fixture.workspace.mark_preview_failed(v1_id, failure.clone()).await.expect("mark failed");
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("status"),
        PreviewStatus::failed(failure.clone()),
    );
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.current, Some(v1_id), "preview failure must not move current");
    assert_eq!(snapshot.revisions.len(), 1, "preview failure must keep saved revision");
    assert_eq!(snapshot.turns.last().expect("turn").revision, Some(v1_id));
    assert!(!fixture.workspace.revision_dir(v1_id).join("preview.mp4").exists());

    // A failed preview does not block saving the next revision.
    let turn2 = begin_turn(&fixture.workspace, "第二版").await;
    let v2 = revision(2, Some(v1_id), turn2.id, 50, vec![]);
    let v2_id = v2.id;
    fixture.workspace.save_revision_only(v2).await.expect("save v2");
    fixture.workspace.finish(turn2.id, Status::Done, None).await;

    // Switching current back to failed v1 and forward to v2 keeps both versions.
    fixture.workspace.update(|project| {
        project.current = Some(v1_id);
        Ok(())
    }).await.expect("activate v1");
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.current, Some(v1_id));
    assert_eq!(snapshot.revisions.len(), 2);
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("status"),
        PreviewStatus::failed(failure.clone()),
    );
    fixture.workspace.update(|project| {
        project.current = Some(v2_id);
        Ok(())
    }).await.expect("activate v2");

    fixture = fixture.reopen().await;
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.current, Some(v2_id));
    assert_eq!(snapshot.revisions.len(), 2);
    assert_eq!(snapshot.turns.len(), 2);
    assert_eq!(snapshot.turns[0].revision, Some(v1_id));
    assert_eq!(snapshot.turns[1].revision, Some(v2_id));
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.expect("status after restart"),
        PreviewStatus::failed(failure),
    );
    assert_eq!(
        fixture.workspace.preview_status(v2_id).await.expect("status after restart"),
        PreviewStatus::saved(),
    );
}

#[tokio::test]
async fn publish_with_staged_video_marks_playable_and_preserves_file() {
    let fixture = Fixture::new("渲染发布可播放").await;
    let turn = begin_turn(&fixture.workspace, "带预览版本").await;
    let v1 = revision(1, None, turn.id, 75, vec![]);
    let v1_id = v1.id;
    let staged = stage_preview(&fixture.workspace, b"fake-mp4", b"fake-poster");
    fixture.workspace.publish(v1, staged).await.expect("publish staged preview");
    fixture.workspace.finish(turn.id, Status::Done, None).await;

    let status = fixture.workspace.preview_status(v1_id).await.expect("status");
    assert_eq!(status, PreviewStatus::playable());
    assert!(status.is_playable());
    let revision_dir = fixture.workspace.revision_dir(v1_id);
    assert_eq!(std::fs::read(revision_dir.join("preview.mp4")).expect("preview.mp4"), b"fake-mp4");
    assert_eq!(std::fs::read(revision_dir.join("poster.jpg")).expect("poster.jpg"), b"fake-poster");

    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.current, Some(v1_id));
    assert_eq!(snapshot.revisions.len(), 1);
    assert_eq!(snapshot.previews.get(&v1_id), Some(&PreviewStatus::playable()));
}

#[tokio::test]
async fn legacy_project_without_preview_field_loads_and_plays_existing_mp4() {
    let fixture = Fixture::new("旧项目兼容").await;
    let turn = begin_turn(&fixture.workspace, "旧版本").await;
    let v1 = revision(1, None, turn.id, 75, vec![]);
    let v1_id = v1.id;

    // Simulate pre-T08 storage: revision and current exist, without a previews map entry.
    fixture.workspace.update(|project| {
        project.turn_mut(v1.turn_id)?.revision = Some(v1_id);
        project.current = Some(v1_id);
        project.revisions.push(v1);
        Ok(())
    }).await.expect("populate legacy revision");
    fixture.workspace.finish(turn.id, Status::Done, None).await;

    let dir = fixture.workspace.revision_dir(v1_id);
    std::fs::create_dir_all(&dir).expect("legacy revision dir");
    std::fs::write(dir.join("preview.mp4"), b"legacy-mp4").expect("legacy movie");
    std::fs::write(dir.join("poster.jpg"), b"legacy-poster").expect("legacy poster");

    // Strip the new optional field to mirror an old project.json exactly.
    let path = fixture.workspace.dir.join("project.json");
    let mut disk: Value = serde_json::from_slice(&std::fs::read(&path).expect("read project.json"))
        .expect("parse project.json");
    assert!(disk.as_object_mut().expect("object").remove("previews").is_none());
    assert!(disk.get("previews").is_none());
    std::fs::write(&path, serde_json::to_vec_pretty(&disk).expect("serialize legacy project")).expect("write legacy project");

    let fixture = fixture.reopen().await;
    let project = fixture.workspace.snapshot().await;
    assert!(project.previews.is_empty(), "old project loads with an empty optional map");
    assert_eq!(fixture.workspace.preview_status(v1_id).await.expect("legacy status"), PreviewStatus::playable());

    let Fixture { _temp, store, workspace, project_id, .. } = fixture;
    let port = 41_802;
    let router = test_router(store, port);
    let video = get(&router, port, &format!("/api/projects/{project_id}/versions/{v1_id}/video")).await;
    assert_eq!(video.status, StatusCode::OK);
    assert_eq!(video.body, b"legacy-mp4");
    let poster = get(&router, port, &format!("/api/projects/{project_id}/versions/{v1_id}/poster")).await;
    assert_eq!(poster.status, StatusCode::OK);
    assert_eq!(poster.body, b"legacy-poster");
    let status = get(&router, port, &format!("/api/projects/{project_id}/versions/{v1_id}/preview")).await;
    assert_eq!(status.status, StatusCode::OK);
    assert_eq!(status.json()["state"], "playable");

    // An old project with no explicit state and no movie safely defaults to Saved.
    std::fs::remove_file(workspace.revision_dir(v1_id).join("preview.mp4")).expect("remove legacy movie");
    assert_eq!(workspace.preview_status(v1_id).await.expect("status without movie"), PreviewStatus::saved());
    let missing_status = get(&router, port, &format!("/api/projects/{project_id}/versions/{v1_id}/preview")).await;
    assert_eq!(missing_status.json()["state"], "saved");
    let missing_video = get(&router, port, &format!("/api/projects/{project_id}/versions/{v1_id}/video")).await;
    assert_eq!(missing_video.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn all_preview_lifecycle_states_persist_across_restart() {
    let fixture = Fixture::new("预览状态持久化").await;

    let t1 = begin_turn(&fixture.workspace, "v1").await;
    let v1 = revision(1, None, t1.id, 25, vec![]);
    let v1_id = v1.id;
    let staged = stage_preview(&fixture.workspace, b"v1-mp4", b"v1-poster");
    fixture.workspace.publish(v1, staged).await.expect("publish v1");
    fixture.workspace.finish(t1.id, Status::Done, None).await;

    let t2 = begin_turn(&fixture.workspace, "v2").await;
    let v2 = revision(2, Some(v1_id), t2.id, 25, vec![]);
    let v2_id = v2.id;
    fixture.workspace.save_revision_only(v2).await.expect("save v2");
    fixture.workspace.finish(t2.id, Status::Done, None).await;
    fixture.workspace.set_preview_state(v2_id, PreviewState::Pending).await.expect("pending v2");

    let t3 = begin_turn(&fixture.workspace, "v3").await;
    let v3 = revision(3, Some(v2_id), t3.id, 25, vec![]);
    let v3_id = v3.id;
    fixture.workspace.save_revision_only(v3).await.expect("save v3");
    fixture.workspace.finish(t3.id, Status::Done, None).await;
    fixture.workspace.set_preview_state(v3_id, PreviewState::Generating).await.expect("generating v3");

    let t4 = begin_turn(&fixture.workspace, "v4").await;
    let v4 = revision(4, Some(v3_id), t4.id, 25, vec![]);
    let v4_id = v4.id;
    fixture.workspace.save_revision_only(v4).await.expect("save v4");
    fixture.workspace.finish(t4.id, Status::Done, None).await;
    let failure = PreviewError::new("render_failed", "合成失败");
    fixture.workspace.mark_preview_failed(v4_id, failure.clone()).await.expect("failed v4");

    let t5 = begin_turn(&fixture.workspace, "v5").await;
    let v5 = revision(5, Some(v4_id), t5.id, 25, vec![]);
    let v5_id = v5.id;
    fixture.workspace.save_revision_only(v5).await.expect("save v5");
    fixture.workspace.finish(t5.id, Status::Done, None).await;

    let fixture = fixture.reopen().await;
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.current, Some(v5_id));
    assert_eq!(
        snapshot.revisions.iter().map(|revision| revision.id).collect::<Vec<_>>(),
        vec![v1_id, v2_id, v3_id, v4_id, v5_id],
    );
    assert_eq!(snapshot.previews.len(), 5);
    assert_eq!(fixture.workspace.preview_status(v1_id).await.expect("v1"), PreviewStatus::playable());
    assert_eq!(fixture.workspace.preview_status(v2_id).await.expect("v2"), PreviewStatus::pending());
    assert_eq!(fixture.workspace.preview_status(v3_id).await.expect("v3"), PreviewStatus::generating());
    assert_eq!(
        fixture.workspace.preview_status(v4_id).await.expect("v4"),
        PreviewStatus::failed(failure),
    );
    assert_eq!(fixture.workspace.preview_status(v5_id).await.expect("v5"), PreviewStatus::saved());
    assert!(!fixture.workspace.revision_dir(v5_id).join("preview.mp4").exists());
}

#[tokio::test]
async fn srt_exports_fixed_revision_without_mp4_when_current_is_another_version() {
    let fixture = Fixture::new("固定版本字幕导出").await;

    let t1 = begin_turn(&fixture.workspace, "第一版").await;
    let v1 = revision(1, None, t1.id, 75, vec![caption(5, 25, "第一版字幕")]);
    let v1_id = v1.id;
    fixture.workspace.save_revision_only(v1).await.expect("save v1");
    fixture.workspace.finish(t1.id, Status::Done, None).await;

    let t2 = begin_turn(&fixture.workspace, "第二版").await;
    let v2 = revision(2, Some(v1_id), t2.id, 75, vec![caption(5, 25, "第二版中文字幕")]);
    let v2_id = v2.id;
    fixture.workspace.save_revision_only(v2).await.expect("save v2");
    fixture.workspace.finish(t2.id, Status::Done, None).await;

    // Current is v1 while the target revision v2 has no preview.mp4.
    fixture.workspace.update(|project| {
        project.current = Some(v1_id);
        Ok(())
    }).await.expect("activate v1");
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1_id));
    assert!(!fixture.workspace.revision_dir(v2_id).join("preview.mp4").exists());

    let Fixture { _temp, store, workspace, project_id, .. } = fixture;
    let port = 41_803;
    let router = test_router(store, port);
    let srt_path = format!("/api/projects/{project_id}/versions/{v2_id}/srt");
    let srt = get(&router, port, &srt_path).await;
    assert_eq!(srt.status, StatusCode::OK);
    let srt_text = srt.text();
    assert!(srt_text.contains("第二版中文字幕"), "SRT must contain the fixed revision transcript: {srt_text}");
    assert!(srt_text.contains("00:00:00,200 --> 00:00:01,000"));
    assert!(!srt_text.contains("第一版字幕"));

    // No-preview reads are explicit 404s with lifecycle state, never 500/panic.
    let video = get(&router, port, &format!("/api/projects/{project_id}/versions/{v2_id}/video")).await;
    assert_eq!(video.status, StatusCode::NOT_FOUND);
    assert_eq!(video.json()["error"], "该版本已保存，尚未生成预览视频");
    let poster = get(&router, port, &format!("/api/projects/{project_id}/versions/{v2_id}/poster")).await;
    assert_eq!(poster.status, StatusCode::NOT_FOUND);
    assert_eq!(poster.json()["error"], "该版本已保存，尚未生成预览封面");
    let preview = get(&router, port, &format!("/api/projects/{project_id}/versions/{v2_id}/preview")).await;
    assert_eq!(preview.status, StatusCode::OK);
    assert_eq!(preview.json()["state"], "saved");

    // A failed preview is queryable with its structured reason and still keeps SRT export.
    workspace
        .mark_preview_failed(v2_id, PreviewError::new("render_failed", "FFmpeg 编码失败"))
        .await
        .expect("mark v2 failed");
    let failed = get(&router, port, &format!("/api/projects/{project_id}/versions/{v2_id}/preview")).await;
    assert_eq!(failed.status, StatusCode::OK);
    assert_eq!(failed.json()["state"], "failed");
    assert_eq!(failed.json()["error"]["code"], "render_failed");
    assert_eq!(failed.json()["error"]["message"], "FFmpeg 编码失败");
    let failed_video = get(&router, port, &format!("/api/projects/{project_id}/versions/{v2_id}/video")).await;
    assert_eq!(failed_video.status, StatusCode::NOT_FOUND);
    assert_eq!(failed_video.json()["error"], "该版本预览视频不可用：FFmpeg 编码失败");
    let srt_after_failure = get(&router, port, &srt_path).await;
    assert_eq!(srt_after_failure.status, StatusCode::OK);
    assert!(srt_after_failure.text().contains("第二版中文字幕"));

    // Switching current to v2 still exports v1's own fixed subtitles.
    workspace.update(|project| {
        project.current = Some(v2_id);
        Ok(())
    }).await.expect("activate v2");
    let v1_srt = get(&router, port, &format!("/api/projects/{project_id}/versions/{v1_id}/srt")).await;
    assert_eq!(v1_srt.status, StatusCode::OK);
    let v1_text = v1_srt.text();
    assert!(v1_text.contains("第一版字幕"));
    assert!(!v1_text.contains("第二版中文字幕"));
}

#[tokio::test]
async fn activate_switches_between_versions_with_and_without_preview() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("data");
    let store = Store::open(&data_dir).expect("open store");
    let created = store.create("切换版本".into()).await.expect("create project");
    let project_id = created.id;
    let workspace = store.get(project_id).await.expect("workspace");

    let t1 = begin_turn(&workspace, "v1").await;
    let v1 = revision(1, None, t1.id, 75, vec![caption(5, 25, "第一版")]);
    let v1_id = v1.id;
    let staged = stage_preview(&workspace, b"v1-preview", b"v1-poster");
    workspace.publish(v1, staged).await.expect("publish v1");
    workspace.finish(t1.id, Status::Done, None).await;

    let t2 = begin_turn(&workspace, "v2").await;
    let v2 = revision(2, Some(v1_id), t2.id, 50, vec![caption(5, 25, "第二版")]);
    let v2_id = v2.id;
    workspace.save_revision_only(v2).await.expect("save v2 without preview");
    workspace.finish(t2.id, Status::Done, None).await;
    assert_eq!(workspace.snapshot().await.current, Some(v2_id));

    let port = 41_804;
    let router = test_router(store, port);
    let current_path = format!("/api/projects/{project_id}/current");

    let to_v1 = post_json(
        &router,
        port,
        &current_path,
        &json!({"expected_revision": v2_id, "revision": v1_id}),
    )
    .await;
    assert_eq!(to_v1.status, StatusCode::OK);
    let body = to_v1.json();
    assert_eq!(body["current"], json!(v1_id));
    assert_eq!(body["revisions"].as_array().expect("revisions").len(), 2);
    let v1_key = v1_id.to_string();
    let v2_key = v2_id.to_string();
    assert_eq!(body["previews"][v1_key.as_str()]["state"], "playable");
    assert_eq!(body["previews"][v2_key.as_str()]["state"], "saved");

    // v1 preview stays readable after switching to no-preview v2 and back.
    let video_v1 = get(&router, port, &format!("/api/projects/{project_id}/versions/{v1_id}/video")).await;
    assert_eq!(video_v1.status, StatusCode::OK);
    assert_eq!(video_v1.body, b"v1-preview");
    let poster_v1 = get(&router, port, &format!("/api/projects/{project_id}/versions/{v1_id}/poster")).await;
    assert_eq!(poster_v1.status, StatusCode::OK);
    assert_eq!(poster_v1.body, b"v1-poster");

    let to_none = post_json(
        &router,
        port,
        &current_path,
        &json!({"expected_revision": v1_id, "revision": null}),
    )
    .await;
    assert_eq!(to_none.status, StatusCode::OK);
    assert_eq!(to_none.json()["current"], Value::Null);

    let to_v2 = post_json(
        &router,
        port,
        &current_path,
        &json!({"expected_revision": null, "revision": v2_id}),
    )
    .await;
    assert_eq!(to_v2.status, StatusCode::OK);
    assert_eq!(to_v2.json()["current"], json!(v2_id));

    // Stale expected_revision is rejected without changing current.
    let stale = post_json(
        &router,
        port,
        &current_path,
        &json!({"expected_revision": v1_id, "revision": v1_id}),
    )
    .await;
    assert_eq!(stale.status, StatusCode::CONFLICT);
    assert_eq!(workspace.snapshot().await.current, Some(v2_id));

    let video_v2 = get(&router, port, &format!("/api/projects/{project_id}/versions/{v2_id}/video")).await;
    assert_eq!(video_v2.status, StatusCode::NOT_FOUND);

    drop(router);
    drop(workspace);
    let reopened = Store::open(&data_dir).expect("reopen store after switching");
    let ws = reopened.get(project_id).await.expect("workspace after reopen");
    let snapshot = ws.snapshot().await;
    assert_eq!(snapshot.current, Some(v2_id));
    assert_eq!(
        snapshot.revisions.iter().map(|revision| revision.id).collect::<Vec<_>>(),
        vec![v1_id, v2_id],
    );
    assert_eq!(ws.preview_status(v1_id).await.expect("v1 status"), PreviewStatus::playable());
    assert_eq!(ws.preview_status(v2_id).await.expect("v2 status"), PreviewStatus::saved());
    assert_eq!(
        std::fs::read(ws.revision_dir(v1_id).join("preview.mp4")).expect("v1 preview"),
        b"v1-preview",
    );
}

#[tokio::test]
async fn invalid_preview_updates_stale_saves_and_missing_files_are_rejected() {
    let fixture = Fixture::new("预览边界").await;
    let t1 = begin_turn(&fixture.workspace, "v1").await;
    let v1 = revision(1, None, t1.id, 25, vec![]);
    let v1_id = v1.id;
    fixture.workspace.save_revision_only(v1).await.expect("save v1");
    fixture.workspace.finish(t1.id, Status::Done, None).await;

    // Stale parent: no partial mutation.
    let t2 = begin_turn(&fixture.workspace, "stale").await;
    let stale_v2 = revision(2, None, t2.id, 25, vec![]);
    let stale_v2_id = stale_v2.id;
    let error = fixture
        .workspace
        .save_revision_only(stale_v2)
        .await
        .expect_err("stale parent must fail");
    assert!(format!("{error:#}").contains("版本已变化"));
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.current, Some(v1_id));
    assert_eq!(snapshot.revisions.len(), 1);
    assert!(snapshot.revisions.iter().all(|revision| revision.id != stale_v2_id));
    assert_eq!(snapshot.previews.len(), 1);
    assert_eq!(snapshot.previews.get(&v1_id), Some(&PreviewStatus::saved()));

    // Unknown revisions cannot receive updates or status queries.
    let unknown = Uuid::new_v4();
    let error = fixture
        .workspace
        .mark_preview_failed(unknown, PreviewError::new("x", "y"))
        .await
        .expect_err("unknown revision must be rejected");
    assert!(format!("{error:#}").contains("找不到该剪辑版本"));
    assert!(fixture.workspace.preview_status(unknown).await.is_err());

    // Generic state update supports failed with a structured default reason.
    fixture.workspace.set_preview_state(v1_id, PreviewState::Failed).await.expect("set failed");
    let failed = fixture.workspace.preview_status(v1_id).await.expect("status");
    assert_eq!(failed.state, PreviewState::Failed);
    assert_eq!(failed.error.as_ref().map(|error| error.code.as_str()), Some("preview_failed"));
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1_id));

    // A stored Playable record cannot be written without an actual preview file.
    let error = fixture
        .workspace
        .set_preview_state(v1_id, PreviewState::Playable)
        .await
        .expect_err("cannot mark Playable without preview.mp4");
    assert!(format!("{error:#}").contains("预览文件不存在"));
    let still_failed = fixture.workspace.preview_status(v1_id).await.expect("status");
    assert_eq!(still_failed.state, PreviewState::Failed);
    assert_eq!(still_failed.error.as_ref().map(|error| error.code.as_str()), Some("preview_failed"));
}

#[tokio::test]
async fn rejects_duplicate_revision_ids_numbers_and_gaps_without_mutation() {
    let fixture = Fixture::new("版本唯一性").await;
    let t1 = begin_turn(&fixture.workspace, "v1").await;
    let v1 = revision(1, None, t1.id, 25, vec![]);
    let v1_id = v1.id;
    fixture.workspace.save_revision_only(v1).await.expect("save v1");
    fixture.workspace.finish(t1.id, Status::Done, None).await;

    // Duplicate revision id must not overwrite v1's preview state or add a second entry.
    let t2 = begin_turn(&fixture.workspace, "duplicate-id").await;
    let project_bytes_before = std::fs::read(fixture.workspace.dir.join("project.json")).expect("read project");
    let duplicate_id = Revision { id: v1_id, ..revision(2, Some(v1_id), t2.id, 25, vec![]) };
    let error = fixture
        .workspace
        .save_revision_only(duplicate_id.clone())
        .await
        .expect_err("duplicate id must fail");
    assert!(format!("{error:#}").contains("已存在"), "{error:#}");
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.revisions.len(), 1);
    assert_eq!(snapshot.current, Some(v1_id));
    assert_eq!(snapshot.previews.get(&v1_id), Some(&PreviewStatus::saved()));

    // Duplicate id through publish also fails before installing or changing state.
    let staged = stage_preview(&fixture.workspace, b"duplicate-preview", b"duplicate-poster");
    let error = fixture
        .workspace
        .publish(duplicate_id, staged)
        .await
        .expect_err("publish duplicate id must fail");
    assert!(format!("{error:#}").contains("已存在"), "{error:#}");
    assert!(
        !fixture.workspace.revision_dir(v1_id).exists(),
        "failed publish must not install a preview directory"
    );
    assert_eq!(fixture.workspace.snapshot().await.previews.get(&v1_id), Some(&PreviewStatus::saved()));
    assert_eq!(
        std::fs::read(fixture.workspace.dir.join("project.json")).expect("read project unchanged"),
        project_bytes_before,
        "failed version writes must not mutate project.json",
    );

    // Duplicate number and gap number are rejected; valid v2 can still commit with the same turn.
    let duplicate_number = revision(1, Some(v1_id), t2.id, 25, vec![]);
    assert!(fixture.workspace.save_revision_only(duplicate_number).await.is_err());
    let gap_number = revision(4, Some(v1_id), t2.id, 25, vec![]);
    assert!(fixture.workspace.save_revision_only(gap_number).await.is_err());
    let v2 = revision(2, Some(v1_id), t2.id, 25, vec![]);
    let v2_id = v2.id;
    fixture.workspace.save_revision_only(v2).await.expect("valid v2");
    fixture.workspace.finish(t2.id, Status::Done, None).await;
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.revisions.len(), 2);
    assert_eq!(snapshot.current, Some(v2_id));
}

#[tokio::test]
async fn preview_state_is_authoritative_for_media_endpoints_and_file_missing() {
    let fixture = Fixture::new("预览状态权威").await;
    let t1 = begin_turn(&fixture.workspace, "v1").await;
    let v1 = revision(1, None, t1.id, 25, vec![]);
    let v1_id = v1.id;
    let staged = stage_preview(&fixture.workspace, b"v1-preview", b"v1-poster");
    fixture.workspace.publish(v1, staged).await.expect("publish v1");
    fixture.workspace.finish(t1.id, Status::Done, None).await;

    let Fixture { _temp, store, workspace, project_id, .. } = fixture;
    let port = 41_880;
    let router = test_router(store, port);
    let version_path = |suffix: &str| format!("/api/projects/{project_id}/versions/{v1_id}/{suffix}");
    let video_path = version_path("video");
    let poster_path = version_path("poster");
    let preview_path = version_path("preview");
    let timeline_path = format!("/api/projects/{project_id}/timeline/version/{v1_id}");

    assert_eq!(get(&router, port, &video_path).await.status, StatusCode::OK);
    assert_eq!(get(&router, port, &poster_path).await.status, StatusCode::OK);
    assert_eq!(get(&router, port, &preview_path).await.json()["state"], "playable");

    // Non-playable states are authoritative even while the old files remain on disk.
    for (state, state_name) in [
        (PreviewState::Generating, "generating"),
        (PreviewState::Failed, "failed"),
        (PreviewState::Saved, "saved"),
    ] {
        workspace.set_preview_state(v1_id, state).await.expect("set state");
        let status = get(&router, port, &preview_path).await;
        assert_eq!(status.status, StatusCode::OK);
        assert_eq!(status.json()["state"], state_name);
        let video = get(&router, port, &video_path).await;
        assert_eq!(video.status, StatusCode::NOT_FOUND, "state={state_name}");
        let poster = get(&router, port, &poster_path).await;
        assert_eq!(poster.status, StatusCode::NOT_FOUND, "state={state_name}");
        let timeline = get(&router, port, &timeline_path).await;
        assert_eq!(timeline.status, StatusCode::NOT_FOUND, "state={state_name}");
    }

    // Returning to Playable is allowed because preview.mp4 exists again.
    workspace.set_preview_state(v1_id, PreviewState::Playable).await.expect("restore playable");
    assert_eq!(get(&router, port, &video_path).await.status, StatusCode::OK);
    assert_eq!(get(&router, port, &poster_path).await.status, StatusCode::OK);

    // Stored Playable with a missing file derives preview_missing and blocks all media routes.
    let preview_file = workspace.revision_dir(v1_id).join("preview.mp4");
    std::fs::write(&preview_file, b"v1-preview").expect("rewrite preview");
    std::fs::remove_file(&preview_file).expect("remove preview");
    let status = get(&router, port, &preview_path).await;
    assert_eq!(status.json()["state"], "failed");
    assert_eq!(status.json()["error"]["code"], "preview_missing");
    assert_eq!(get(&router, port, &video_path).await.status, StatusCode::NOT_FOUND);
    assert_eq!(get(&router, port, &poster_path).await.status, StatusCode::NOT_FOUND);
    assert_eq!(get(&router, port, &timeline_path).await.status, StatusCode::NOT_FOUND);

    // Restoring the file restores the derived playable state without rewriting the record.
    std::fs::write(&preview_file, b"v1-preview").expect("restore preview file");
    assert_eq!(workspace.preview_status(v1_id).await.expect("status").state, PreviewState::Playable);
    assert_eq!(get(&router, port, &video_path).await.status, StatusCode::OK);

    // Legacy project without a previews entry still derives Playable from the file;
    // an explicit non-playable record on that file remains authoritative.
    workspace
        .update(|project| {
            project.previews.remove(&v1_id);
            Ok(())
        })
        .await
        .expect("simulate legacy missing record");
    assert_eq!(workspace.preview_status(v1_id).await.expect("legacy").state, PreviewState::Playable);
    assert_eq!(get(&router, port, &video_path).await.status, StatusCode::OK);
    workspace
        .mark_preview_failed(v1_id, PreviewError::new("render_failed", "旧文件不再可用"))
        .await
        .expect("mark failed with old file present");
    assert_eq!(get(&router, port, &video_path).await.status, StatusCode::NOT_FOUND);
    assert_eq!(get(&router, port, &poster_path).await.status, StatusCode::NOT_FOUND);
}
