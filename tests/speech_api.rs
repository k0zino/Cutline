//! T29 HTTP API integration tests for explicit speech index registration,
//! `cutline.speech.v1` submissions and revision seam/join records.
//!
//! All tests use an isolated tempdir Store/Workspace plus `api::routes` with
//! in-process `tower::ServiceExt::oneshot` requests. They do not call FFmpeg,
//! transcription, or any network.

use std::{fs, path::PathBuf, sync::Arc};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use cutline::{
    agent::Provider,
    api,
    application::speech::{
        SpeechIndexRegistrationOutcome, SpeechRevisionRecord, SpeechSubmitOutcome,
        load_revision_speech_records, speech_index_path, speech_revision_record_path,
        SPEECH_INDEX_DIR, SPEECH_REVISION_RECORD_DIR,
    },
    audio::{Analysis, Cue, Mix, Sound},
    media::{EngineStatus, Engines},
    project::{
        Asset, Caption, CaptionColor, CaptionPosition, CaptionStyle, Clip, Overlay,
        OverlayMode, OverlaySource, Revision,
    },
    store::{Store, Workspace},
    time::Rate,
};
use serde_json::{json, Value};
use tower::ServiceExt;
use uuid::Uuid;

const PORT: u16 = 41_929;

struct Fixture {
    _temp: tempfile::TempDir,
    data_dir: PathBuf,
    app: Arc<api::App>,
    router: Router,
    workspace: Arc<Workspace>,
    project_id: Uuid,
    asset_id: Uuid,
    shot_asset_id: Uuid,
    base_revision_id: Uuid,
}

fn test_app(store: Store) -> api::App {
    let provider = Provider::from_env().expect("default provider config");
    api::App {
        store,
        engines: Engines::from_env(),
        health: EngineStatus {
            filmcraft: false,
            ffmpeg: false,
            ffprobe: false,
        },
        provider: tokio::sync::RwLock::new(provider),
        pi: None,
    }
}

impl Fixture {
    async fn new(name: &str) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let data_dir = temp.path().join("data");
        let store = Store::open(&data_dir).expect("open store");
        let created = store.create(name.into()).await.expect("create project");
        let project_id = created.id;
        let workspace = store.get(project_id).await.expect("workspace");

        let asset_id = Uuid::new_v4();
        let shot_asset_id = Uuid::new_v4();
        let sound_id = Uuid::new_v4();
        let c1 = Uuid::new_v4();
        let c2 = Uuid::new_v4();
        let caption_id = Uuid::new_v4();
        let overlay_id = Uuid::new_v4();
        let base_revision_id = Uuid::new_v4();
        let revision = Revision {
            id: base_revision_id,
            number: 1,
            parent: None,
            actor: "test".into(),
            turn_id: Uuid::new_v4(),
            clips: vec![clip(c1, asset_id, 0, 0, 60), clip(c2, asset_id, 60, 72, 120)],
            rate: rate25(),
            width: 1920,
            height: 1080,
            frames: 108,
            focus_frame: 0,
            mix: Mix {
                source_gain_db: 0.0,
                duck_music: false,
                cues: vec![cue(sound_id, "music", 2000, 0, 1000, -12.0)],
            },
            overlays: vec![overlay(overlay_id, asset_id, 50, 58, 10)],
            captions: vec![caption(caption_id, 62, 78, "c2 caption")],
        };
        workspace
            .update(|project| {
                project.rate = Some(rate25());
                project.assets = vec![asset(asset_id, 300), asset(shot_asset_id, 100)];
                project.sounds = vec![sound(sound_id)];
                project.revisions = vec![revision];
                project.current = Some(base_revision_id);
                Ok(())
            })
            .await
            .expect("seed fixture project");

        let app = Arc::new(test_app(store));
        let router = api::routes(app.clone(), PORT);
        Self {
            _temp: temp,
            data_dir,
            app,
            router,
            workspace,
            project_id,
            asset_id,
            shot_asset_id,
            base_revision_id,
        }
    }

    async fn reopen(self) -> Self {
        let Self {
            _temp,
            data_dir,
            app,
            router,
            workspace,
            project_id,
            asset_id,
            shot_asset_id,
            base_revision_id,
        } = self;
        drop(router);
        drop(app);
        drop(workspace);
        let store = Store::open(&data_dir).expect("reopen store");
        let workspace = store.get(project_id).await.expect("workspace after reopen");
        let app = Arc::new(test_app(store));
        let router = api::routes(app.clone(), PORT);
        Self {
            _temp,
            data_dir,
            app,
            router,
            workspace,
            project_id,
            asset_id,
            shot_asset_id,
            base_revision_id,
        }
    }
}

fn rate25() -> Rate {
    Rate { num: 25, den: 1 }
}

fn asset(id: Uuid, frames: i64) -> Asset {
    Asset {
        id,
        name: format!("asset-{id}"),
        extension: "mp4".into(),
        width: 1920,
        height: 1080,
        frames,
        has_audio: true,
        cuts: Vec::new(),
        samples: Vec::new(),
        external_path: None,
        workspace_rel: None,
    }
}

fn sound(id: Uuid) -> Sound {
    Sound {
        id,
        turn_id: None,
        name: "music".into(),
        credit: None,
        synth: None,
        analysis: Analysis {
            duration_ms: 20_000,
            lufs: None,
            true_peak_db: None,
            strongest_ms: 0,
            rms_bin_ms: 0,
            attacks_ms: Vec::new(),
            quiet_ms: Vec::new(),
            rms_db: Vec::new(),
        },
        workspace_rel: None,
    }
}

fn clip(id: Uuid, asset_id: Uuid, start_frame: i64, in_frame: i64, out_frame: i64) -> Clip {
    Clip {
        id,
        asset_id,
        in_frame,
        out_frame,
        start_frame,
        scale: 1.0,
        focus_x: 50,
        focus_y: 50,
        speed: 1.0,
        gain_db: 0.0,
        transition_in: None,
    }
}

fn caption(id: Uuid, start: i64, end: i64, text: &str) -> Caption {
    Caption {
        transcript_asset: None,
        id,
        start_frame: start,
        end_frame: end,
        text: text.into(),
        style: CaptionStyle::Subtitle,
        position: CaptionPosition::Bottom,
        color: CaptionColor::White,
        size: 100,
        highlight: None,
    }
}

fn overlay(id: Uuid, asset_id: Uuid, start: i64, end: i64, in_frame: i64) -> Overlay {
    Overlay {
        id,
        track: 1,
        source: OverlaySource::Asset {
            id: asset_id,
            in_frame,
        },
        start_frame: start,
        end_frame: end,
        mode: OverlayMode::Pip,
        x: 72,
        y: 8,
        width_pct: 24,
        opacity: 100,
        fade_frames: 2,
        scale: 1.0,
        focus_x: 50,
        focus_y: 50,
        speed: 1.0,
        gain_db: -96.0,
    }
}

fn cue(sound_id: Uuid, role: &str, at_ms: u32, in_ms: u32, duration_ms: u32, gain_db: f32) -> Cue {
    Cue::from_parts(sound_id, role, at_ms, in_ms, 0, duration_ms, gain_db, 100, 100)
        .expect("valid cue")
}

fn word_json(
    id: &str,
    source_start: i64,
    source_end: i64,
    timeline_start: i64,
    timeline_end: i64,
) -> Value {
    json!({
        "id": id,
        "source_start_frame": source_start,
        "source_end_frame": source_end,
        "timeline_start_frame": timeline_start,
        "timeline_end_frame": timeline_end,
    })
}

fn snapshot_value(
    project_id: &str,
    snapshot_id: &str,
    revision_id: &str,
    locked_word: bool,
) -> Value {
    json!({
        "snapshot_id": snapshot_id,
        "project_id": project_id,
        "revision_id": revision_id,
        "clips": [
            {
                "id": "c1",
                "sentences": [{
                    "id": "s1",
                    "words": [{"id": "w1", "locked": locked_word}]
                }]
            },
            {
                "id": "c2",
                "sentences": [{
                    "id": "s21",
                    "words": [{"id": "w21"}]
                }]
            }
        ],
        "joins": [
            {
                "id": "j2",
                "left_source": "assetA",
                "right_source": "assetA",
                "breath_available": true,
                "state": "available"
            }
        ],
        "shots": [{"id": "shot7"}]
    })
}

fn timing_value(
    project_id: &str,
    snapshot_id: &str,
    revision_id: &str,
    current_revision_id: Option<&str>,
) -> Value {
    let mut value = json!({
        "snapshot_id": snapshot_id,
        "project_id": project_id,
        "revision_id": revision_id,
        "rate": {"num": 25, "den": 1},
        "clips": [
            {
                "id": "c1",
                "source_id": "assetA",
                "source_in_frame": 0,
                "source_out_frame": 60,
                "speed": 1.0,
                "timeline_start_frame": 0,
                "timeline_end_frame": 60,
                "sentences": [{
                    "id": "s1",
                    "words": [word_json("w1", 5, 10, 5, 10)]
                }]
            },
            {
                "id": "c2",
                "source_id": "assetA",
                "source_in_frame": 72,
                "source_out_frame": 120,
                "speed": 1.0,
                "timeline_start_frame": 60,
                "timeline_end_frame": 108,
                "sentences": [{
                    "id": "s21",
                    "words": [word_json("w21", 72, 92, 60, 80)]
                }]
            }
        ],
        "joins": [{
            "id": "j2",
            "timeline_frame": 60,
            "left_source_frame": 60,
            "right_source_frame": 72,
            "recoverable_source_start_frame": 60,
            "recoverable_source_end_frame": 72,
            "restore_speed": 1.0
        }],
        "shots": [{
            "id": "shot7",
            "asset_id": "assetShot",
            "source_in_frame": 0,
            "source_out_frame": 100,
            "speed": 1.0,
            "track": 1
        }]
    });
    if let Some(current) = current_revision_id {
        value["current_revision_id"] = json!(current);
    }
    value
}

fn asset_map_value(fx: &Fixture) -> Value {
    json!({
        "assetA": fx.asset_id,
        "assetShot": fx.shot_asset_id,
    })
}

fn registration(
    fx: &Fixture,
    snapshot_id: &str,
    revision_id: &str,
    locked_word: bool,
    current_revision_id: Option<&str>,
) -> Value {
    let project_id = fx.project_id.to_string();
    json!({
        "snapshot": snapshot_value(&project_id, snapshot_id, revision_id, locked_word),
        "timing": timing_value(&project_id, snapshot_id, revision_id, current_revision_id),
        "asset_map": asset_map_value(fx),
    })
}

fn default_registration(fx: &Fixture) -> Value {
    registration(fx, "idxR", "v1", false, Some("v1"))
}

fn valid_edits() -> Value {
    json!([
        {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"},
        {"op": "restore_pause", "join": "j2", "amount": "one_breath"},
        {"op": "cover_speech", "clip": "c2", "sentence": "s21", "shot": "shot7"}
    ])
}

fn request_json(
    fx: &Fixture,
    snapshot_id: &str,
    expected_revision: &str,
    request_id: &str,
    edits: Value,
) -> Value {
    json!({
        "schema": "cutline.speech.v1",
        "project_id": fx.project_id.to_string(),
        "expected_revision": expected_revision,
        "index_snapshot": snapshot_id,
        "request_id": request_id,
        "edits": edits,
    })
}

fn valid_request(fx: &Fixture, request_id: &str) -> Value {
    request_json(fx, "idxR", "v1", request_id, valid_edits())
}

fn indexes_path(project_id: Uuid) -> String {
    format!("/api/projects/{project_id}/speech/indexes")
}

fn edits_path(project_id: Uuid) -> String {
    format!("/api/projects/{project_id}/speech/edits")
}

fn records_path(project_id: Uuid, version: &str) -> String {
    format!("/api/projects/{project_id}/speech/revisions/{version}/records")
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
    let raw = serde_json::to_string(body).expect("serialize request JSON");
    post_raw(router, port, path, &raw).await
}

async fn post_raw(router: &Router, port: u16, path: &str, body: &str) -> TestResponse {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::HOST, format!("127.0.0.1:{port}"))
        .header("x-cutline-client", "local")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .expect("build POST request");
    send(router, request).await
}

fn assert_no_leaks(text: &str, workspace: &Workspace) {
    let workspace_text = workspace.dir.to_string_lossy();
    assert!(
        !text.contains(workspace_text.as_ref()),
        "response leaked absolute workspace path: {text}"
    );
    assert!(
        !text.contains(workspace.session_token()),
        "response leaked session token: {text}"
    );
    assert!(
        !text.contains("/data/projects/"),
        "response leaked project data path: {text}"
    );
}

fn assert_structured_error(
    response: &TestResponse,
    expected_status: StatusCode,
    expected_code: &str,
    workspace: &Workspace,
) -> Value {
    assert_eq!(
        response.status,
        expected_status,
        "unexpected status; body={}",
        response.text()
    );
    let text = response.text();
    assert_no_leaks(&text, workspace);
    let value = response.json();
    assert!(value.is_object(), "error response must be a JSON object: {value}");
    assert_eq!(value["ok"], false, "error response must have ok:false: {value}");
    let error = &value["error"];
    assert!(error.is_object(), "error must be an object: {value}");
    assert_eq!(error["code"], expected_code, "unexpected error code: {value}");
    assert!(
        error["path"].as_str().is_some_and(|path| !path.is_empty()),
        "error path must be non-empty: {value}"
    );
    assert!(
        error["message"].as_str().is_some_and(|message| !message.is_empty()),
        "error message must be non-empty: {value}"
    );
    assert!(error["context"].is_object(), "error context must be an object: {value}");
    value
}

fn project_bytes(workspace: &Workspace) -> Vec<u8> {
    fs::read(workspace.dir.join("project.json")).expect("read project.json")
}

fn seam_record_files(workspace: &Workspace) -> Vec<PathBuf> {
    let dir = workspace.dir.join(SPEECH_REVISION_RECORD_DIR);
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    files
}

#[tokio::test]
async fn local_middleware_guards_speech_routes_and_old_routes_keep_behavior() {
    let fx = Fixture::new("HTTP 中间件").await;
    let path = indexes_path(fx.project_id);
    let registration_body = default_registration(&fx).to_string();

    // Wrong Host is rejected before the handler.
    let request = Request::builder()
        .method("POST")
        .uri(&path)
        .header(header::HOST, format!("evil.example:{PORT}"))
        .header("x-cutline-client", "local")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(registration_body.clone()))
        .expect("bad host request");
    let response = send(&fx.router, request).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    // Missing or wrong X-Cutline-Client is rejected for POST.
    for client in [None, Some("remote")] {
        let mut builder = Request::builder()
            .method("POST")
            .uri(&path)
            .header(header::HOST, format!("127.0.0.1:{PORT}"))
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(client) = client {
            builder = builder.header("x-cutline-client", client);
        }
        let request = builder
            .body(Body::from(registration_body.clone()))
            .expect("client header request");
        let response = send(&fx.router, request).await;
        assert_eq!(response.status, StatusCode::FORBIDDEN);
    }

    // Cross-origin POST is rejected; same-origin localhost passes through.
    let request = Request::builder()
        .method("POST")
        .uri(&path)
        .header(header::HOST, format!("127.0.0.1:{PORT}"))
        .header(header::ORIGIN, "http://evil.example")
        .header("x-cutline-client", "local")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(registration_body.clone()))
        .expect("bad origin request");
    let response = send(&fx.router, request).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    let request = Request::builder()
        .method("POST")
        .uri(&path)
        .header(header::HOST, format!("localhost:{PORT}"))
        .header(header::ORIGIN, format!("http://localhost:{PORT}"))
        .header("x-cutline-client", "local")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{bad"))
        .expect("same origin invalid JSON request");
    let response = send(&fx.router, request).await;
    assert_structured_error(&response, StatusCode::BAD_REQUEST, "invalid_request", &fx.workspace);

    // GET records still requires a local Host.
    for host in [format!("evil.example:{PORT}"), "127.0.0.1:1".to_owned()] {
        let request = Request::builder()
            .method("GET")
            .uri(records_path(fx.project_id, "v1"))
            .header(header::HOST, host)
            .body(Body::empty())
            .expect("bad host GET");
        let response = send(&fx.router, request).await;
        assert_eq!(response.status, StatusCode::FORBIDDEN);
    }

    // New speech routes no longer need an internal token or an active Pi turn.
    assert!(fx.workspace.snapshot().await.turns.is_empty());
    let response = post_json(&fx.router, PORT, &path, &default_registration(&fx)).await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    assert_no_leaks(&response.text(), &fx.workspace);
    assert!(fx.workspace.snapshot().await.turns.is_empty());

    // Old internal tool route keeps its token/active-turn guard.
    let request = Request::builder()
        .method("POST")
        .uri(format!("/api/projects/{}/internal/tool", fx.project_id))
        .header(header::HOST, format!("127.0.0.1:{PORT}"))
        .header("x-cutline-client", "local")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"tool": "inspect_project", "arguments": {"compact": true}}).to_string(),
        ))
        .expect("internal tool request");
    let response = send(&fx.router, request).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    // Old routes keep the `{"error": "<message>"}` shape.
    let missing = Uuid::new_v4();
    let response = get(&fx.router, PORT, &format!("/api/projects/{missing}")).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    assert_eq!(response.json(), json!({"error": "找不到该项目"}));

    let response = post_json(
        &fx.router,
        PORT,
        &format!("/api/projects/{missing}/edits"),
        &json!({"action": "remove_range"}),
    )
    .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    assert_eq!(response.json(), json!({"error": "找不到该项目"}));

    let response = post_json(
        &fx.router,
        PORT,
        &format!("/api/projects/{}/edits", fx.project_id),
        &json!({"action": "remove_range"}),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "body={}",
        response.text()
    );
    assert_eq!(response.json(), json!({"error": "剪辑需要 FFmpeg 和 FFprobe"}));

    // New routes return structured 404s for missing projects.
    for path in [
        indexes_path(missing),
        edits_path(missing),
        records_path(missing, "v1"),
    ] {
        let response = if path.ends_with("/records") {
            get(&fx.router, PORT, &path).await
        } else {
            post_json(&fx.router, PORT, &path, &default_registration(&fx)).await
        };
        assert_structured_error(
            &response,
            StatusCode::NOT_FOUND,
            "project_not_found",
            &fx.workspace,
        );
    }
}

#[tokio::test]
async fn register_http_persists_replays_conflicts_and_reports_corruption() {
    let fx = Fixture::new("HTTP 注册幂等").await;
    let baseline = project_bytes(&fx.workspace);
    let index_path = speech_index_path(&fx.workspace, "idxR");
    let body = default_registration(&fx);

    let first = post_json(&fx.router, PORT, &indexes_path(fx.project_id), &body).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text());
    assert_no_leaks(&first.text(), &fx.workspace);
    let first_json = first.json();
    let outcome: SpeechIndexRegistrationOutcome =
        serde_json::from_value(first_json.clone()).expect("strict registration outcome");
    assert_eq!(outcome.snapshot_id, "idxR");
    assert_eq!(outcome.project_id, fx.project_id);
    assert_eq!(outcome.revision_id, "v1");
    assert_eq!(outcome.resolved_revision_id, fx.base_revision_id);
    assert!(!outcome.stale);
    assert!(!outcome.replayed);
    assert_eq!(outcome.asset_map_digest.len(), 64);
    assert_eq!(first_json["snapshot_id"], "idxR");
    assert_eq!(first_json["replayed"], false);
    assert!(index_path.is_file());
    let index_bytes = fs::read(&index_path).expect("index bytes");

    let second = post_json(&fx.router, PORT, &indexes_path(fx.project_id), &body).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.text());
    let second_json = second.json();
    assert_eq!(second_json["replayed"], true);
    assert_eq!(second_json["stale"], false);
    assert_eq!(second_json["asset_map_digest"], first_json["asset_map_digest"]);
    assert_eq!(fs::read(&index_path).expect("index bytes"), index_bytes);

    // Same snapshot_id with different content is a conflict and never overwrites.
    let conflicting = registration(&fx, "idxR", "v1", true, Some("v1"));
    let conflict = post_json(&fx.router, PORT, &indexes_path(fx.project_id), &conflicting).await;
    let value = assert_structured_error(
        &conflict,
        StatusCode::CONFLICT,
        "snapshot_conflict",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["snapshot_id"], "idxR");
    assert_eq!(fs::read(&index_path).expect("index bytes"), index_bytes);

    // Corrupt persisted index returns 500 corrupt_record and is not overwritten.
    fs::write(&index_path, b"{truncated").expect("corrupt index");
    let corrupt = post_json(&fx.router, PORT, &indexes_path(fx.project_id), &body).await;
    let value = assert_structured_error(
        &corrupt,
        StatusCode::INTERNAL_SERVER_ERROR,
        "corrupt_record",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "invalid_json");
    assert_eq!(fs::read(&index_path).expect("corrupt bytes"), b"{truncated");

    assert_eq!(project_bytes(&fx.workspace), baseline);
    assert_eq!(fx.workspace.snapshot().await.revisions.len(), 1);
}

#[tokio::test]
async fn register_http_rejects_malformed_bodies_bindings_and_missing_projects_without_writes() {
    let fx = Fixture::new("HTTP 注册校验").await;
    let path = indexes_path(fx.project_id);
    let baseline = project_bytes(&fx.workspace);
    let index_dir = fx.workspace.dir.join(SPEECH_INDEX_DIR);
    let assert_no_index_written = || {
        if index_dir.exists() {
            assert!(
                fs::read_dir(&index_dir).expect("index dir").next().is_none(),
                "rejected registration must not write an index file"
            );
        }
    };

    for raw in ["{bad", "[]"] {
        let response = post_raw(&fx.router, PORT, &path, raw).await;
        assert_structured_error(
            &response,
            StatusCode::BAD_REQUEST,
            "invalid_request",
            &fx.workspace,
        );
    }

    // Duplicate JSON keys are rejected strictly.
    let compact = default_registration(&fx).to_string();
    let duplicate = format!(r#"{{"snapshot":null,{}"#, &compact[1..]);
    let response = post_raw(&fx.router, PORT, &path, &duplicate).await;
    let value = assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "invalid_request",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "duplicate_json_key");

    // Unknown root field / wrapper / nested unknown field.
    let mut unknown_root = default_registration(&fx);
    unknown_root["extra"] = json!(true);
    let response = post_json(&fx.router, PORT, &path, &unknown_root).await;
    assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "invalid_request",
        &fx.workspace,
    );

    let response = post_json(
        &fx.router,
        PORT,
        &path,
        &json!({"request": default_registration(&fx)}),
    )
    .await;
    assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "invalid_request",
        &fx.workspace,
    );

    let mut unknown_snapshot = default_registration(&fx);
    unknown_snapshot["snapshot"]["extra"] = json!(1);
    let response = post_json(&fx.router, PORT, &path, &unknown_snapshot).await;
    assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "invalid_request",
        &fx.workspace,
    );

    let mut unknown_timing_clip = default_registration(&fx);
    unknown_timing_clip["timing"]["clips"][0]["extra"] = json!(1);
    let response = post_json(&fx.router, PORT, &path, &unknown_timing_clip).await;
    assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "invalid_request",
        &fx.workspace,
    );

    // Rate keys are checked strictly even though time::Rate ignores extras.
    let mut unknown_rate = default_registration(&fx);
    unknown_rate["timing"]["rate"]["extra"] = json!(1);
    let response = post_json(&fx.router, PORT, &path, &unknown_rate).await;
    let value = assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "invalid_request",
        &fx.workspace,
    );
    assert_eq!(value["error"]["path"], "timing.rate");
    assert_eq!(value["error"]["context"]["reason"], "unknown_rate_field");
    assert_no_index_written();

    // Snapshot project id mismatch -> 409 project_mismatch.
    let other_project = Uuid::new_v4().to_string();
    let mut wrong_project = default_registration(&fx);
    wrong_project["snapshot"]["project_id"] = json!(other_project);
    wrong_project["timing"]["project_id"] = json!(other_project);
    let response = post_json(&fx.router, PORT, &path, &wrong_project).await;
    let value = assert_structured_error(
        &response,
        StatusCode::CONFLICT,
        "project_mismatch",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "project_id_mismatch");
    assert_no_index_written();

    // Wrong workspace: first project's registration sent to a second project route.
    let second = fx
        .app
        .store
        .create("第二项目".into())
        .await
        .expect("second project");
    let second_workspace = fx.app.store.get(second.id).await.expect("second workspace");
    let response = post_json(
        &fx.router,
        PORT,
        &indexes_path(second.id),
        &default_registration(&fx),
    )
    .await;
    let value = assert_structured_error(
        &response,
        StatusCode::CONFLICT,
        "project_mismatch",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "project_id_mismatch");
    assert!(!speech_index_path(&second_workspace, "idxR").exists());

    // Mapping missing / extra / wrong asset / unknown asset.
    let mut missing_map = default_registration(&fx);
    missing_map["asset_map"]
        .as_object_mut()
        .unwrap()
        .remove("assetShot");
    let response = post_json(&fx.router, PORT, &path, &missing_map).await;
    let value = assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "asset_mapping_missing",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["missing_source_ids"], json!(["assetShot"]));

    let mut extra_map = default_registration(&fx);
    extra_map["asset_map"]["ghost"] = json!(fx.asset_id);
    let response = post_json(&fx.router, PORT, &path, &extra_map).await;
    let value = assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "asset_mapping_invalid",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "unknown_source_id");

    let mut wrong_asset = default_registration(&fx);
    wrong_asset["asset_map"]["assetA"] = json!(fx.shot_asset_id);
    let response = post_json(&fx.router, PORT, &path, &wrong_asset).await;
    let value = assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "asset_mapping_invalid",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "source_asset_mismatch");

    let mut unknown_asset = default_registration(&fx);
    unknown_asset["asset_map"]["assetShot"] = json!(Uuid::new_v4());
    let response = post_json(&fx.router, PORT, &path, &unknown_asset).await;
    let value = assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "asset_mapping_invalid",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "asset_not_found");

    // Timing geometry mismatch (internally consistent shift, rejected at binding).
    let mut wrong_geometry = default_registration(&fx);
    wrong_geometry["timing"]["clips"][1]["source_in_frame"] = json!(84);
    wrong_geometry["timing"]["clips"][1]["source_out_frame"] = json!(132);
    wrong_geometry["timing"]["clips"][1]["sentences"][0]["words"][0]["source_start_frame"] = json!(84);
    wrong_geometry["timing"]["clips"][1]["sentences"][0]["words"][0]["source_end_frame"] = json!(104);
    let response = post_json(&fx.router, PORT, &path, &wrong_geometry).await;
    let value = assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "invalid_timing",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "source_in_mismatch");

    let mut wrong_rate = default_registration(&fx);
    wrong_rate["timing"]["rate"] = json!({"num": 30000, "den": 1001});
    let response = post_json(&fx.router, PORT, &path, &wrong_rate).await;
    let value = assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "invalid_timing",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "timing_rate_mismatch");

    // Revision aliases / missing revisions / overlong snapshot IDs.
    let response = post_json(
        &fx.router,
        PORT,
        &path,
        &registration(&fx, "idxMissingRev", "v99", false, Some("v99")),
    )
    .await;
    assert_structured_error(
        &response,
        StatusCode::NOT_FOUND,
        "revision_not_found",
        &fx.workspace,
    );

    let response = post_json(
        &fx.router,
        PORT,
        &path,
        &registration(&fx, "idxUnstable", "current", false, Some("current")),
    )
    .await;
    let value = assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "invalid_snapshot",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "unstable_revision_alias");

    let too_long = "x".repeat(257);
    let response = post_json(
        &fx.router,
        PORT,
        &path,
        &registration(&fx, &too_long, "v1", false, Some("v1")),
    )
    .await;
    assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "invalid_snapshot",
        &fx.workspace,
    );

    assert_no_index_written();
    assert_eq!(project_bytes(&fx.workspace), baseline);
    assert_eq!(fx.workspace.snapshot().await.revisions.len(), 1);
    assert!(seam_record_files(&fx.workspace).is_empty());

    let missing_project = Uuid::new_v4();
    let response = post_json(
        &fx.router,
        PORT,
        &indexes_path(missing_project),
        &default_registration(&fx),
    )
    .await;
    assert_structured_error(
        &response,
        StatusCode::NOT_FOUND,
        "project_not_found",
        &fx.workspace,
    );
}

#[tokio::test]
async fn submit_http_commits_remove_restore_cover_replays_and_serves_records_by_alias() {
    let fx = Fixture::new("HTTP 提交").await;
    let registered = post_json(
        &fx.router,
        PORT,
        &indexes_path(fx.project_id),
        &default_registration(&fx),
    )
    .await;
    assert_eq!(registered.status, StatusCode::CREATED, "{}", registered.text());

    let request = request_json(&fx, "idxR", "v1", "req-1", valid_edits());
    let submitted = post_json(&fx.router, PORT, &edits_path(fx.project_id), &request).await;
    assert_eq!(submitted.status, StatusCode::CREATED, "{}", submitted.text());
    assert_no_leaks(&submitted.text(), &fx.workspace);
    let body = submitted.json();
    let outcome: SpeechSubmitOutcome =
        serde_json::from_value(body.clone()).expect("strict submit outcome JSON");
    assert!(!outcome.replayed);
    assert!(!outcome.seams_repaired);
    assert_eq!(outcome.project_id, fx.project_id);
    assert_eq!(outcome.request_id, "req-1");
    assert_eq!(outcome.snapshot_id, "idxR");
    assert_eq!(outcome.parent_revision, "v1");
    assert_eq!(outcome.parent_revision_id, fx.base_revision_id);
    assert_eq!(outcome.revision_number, 2);
    assert_eq!(outcome.current_revision_id, Some(outcome.revision_id));
    assert_eq!(outcome.version_count, 2);
    assert_eq!(outcome.seam_records.len(), 1);
    assert_eq!(outcome.join_records.len(), 1);
    assert_eq!(outcome.operations.restores.len(), 1);
    assert_eq!(outcome.operations.covers.len(), 1);
    assert_eq!(body["replayed"], false);
    assert_eq!(body["revision_id"], json!(outcome.revision_id));
    let revision_id = outcome.revision_id;

    let snapshot = fx.workspace.snapshot().await;
    assert_eq!(snapshot.current, Some(revision_id));
    assert_eq!(snapshot.revisions.len(), 2);
    assert_eq!(snapshot.revisions[1].number, 2);
    assert_eq!(snapshot.revisions[1].parent, Some(fx.base_revision_id));
    assert!(
        snapshot.turns.is_empty(),
        "speech HTTP commit must not require or create a Pi turn"
    );

    let record_path = speech_revision_record_path(&fx.workspace, revision_id);
    assert!(record_path.is_file());
    let record_bytes = fs::read(&record_path).expect("record bytes");
    let project_after_commit = project_bytes(&fx.workspace);

    let records_by_id = get(
        &fx.router,
        PORT,
        &records_path(fx.project_id, &revision_id.to_string()),
    )
    .await;
    assert_eq!(records_by_id.status, StatusCode::OK, "{}", records_by_id.text());
    assert_no_leaks(&records_by_id.text(), &fx.workspace);
    let record: SpeechRevisionRecord =
        serde_json::from_value(records_by_id.json()).expect("strict record JSON");
    assert_eq!(record.schema_version, 1);
    assert_eq!(record.project_id, fx.project_id);
    assert_eq!(record.request_id, "req-1");
    assert_eq!(record.snapshot_id, "idxR");
    assert_eq!(record.parent_revision, "v1");
    assert_eq!(record.parent_revision_id, fx.base_revision_id);
    assert_eq!(record.revision_id, revision_id);
    assert_eq!(record.revision_number, 2);
    assert_eq!(record.plan, outcome.plan);
    assert_eq!(record.operations, outcome.operations);
    assert_eq!(record.seam_records, outcome.seam_records);
    assert_eq!(record.join_records, outcome.join_records);
    let record_raw = records_by_id.body.clone();

    for alias in [
        "v2".to_owned(),
        "r2".to_owned(),
        "version2".to_owned(),
        "rev2".to_owned(),
        revision_id.to_string().to_uppercase(),
    ] {
        let response = get(&fx.router, PORT, &records_path(fx.project_id, &alias)).await;
        assert_eq!(
            response.status,
            StatusCode::OK,
            "alias {alias} body={}",
            response.text()
        );
        assert_eq!(
            response.body, record_raw,
            "alias {alias} must return identical stable JSON"
        );
    }

    // GET records is read-only.
    assert_eq!(project_bytes(&fx.workspace), project_after_commit);
    assert_eq!(fs::read(&record_path).expect("record bytes"), record_bytes);
    assert_eq!(fx.workspace.snapshot().await.revisions.len(), 2);

    // Existing revision without a speech record and unknown revisions are 404.
    let missing_record = get(&fx.router, PORT, &records_path(fx.project_id, "v1")).await;
    let value = assert_structured_error(
        &missing_record,
        StatusCode::NOT_FOUND,
        "revision_not_found",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "speech_record_not_found");

    let unknown_version = get(&fx.router, PORT, &records_path(fx.project_id, "v99")).await;
    let value = assert_structured_error(
        &unknown_version,
        StatusCode::NOT_FOUND,
        "revision_not_found",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "revision_not_found");

    // Replay with same typed content but different raw JSON formatting/key order.
    let replay_raw = format!(
        r#"{{"edits":{},"request_id":"req-1","index_snapshot":"idxR","expected_revision":"v1","project_id":"{}","schema":"cutline.speech.v1"}}"#,
        serde_json::to_string(&valid_edits()).expect("edits json"),
        fx.project_id
    );
    let replay = post_raw(&fx.router, PORT, &edits_path(fx.project_id), &replay_raw).await;
    assert_eq!(replay.status, StatusCode::OK, "{}", replay.text());
    let replay_outcome: SpeechSubmitOutcome =
        serde_json::from_value(replay.json()).expect("strict replay outcome");
    assert!(replay_outcome.replayed);
    assert!(!replay_outcome.seams_repaired);
    assert_eq!(replay_outcome.revision_id, revision_id);
    assert_eq!(replay_outcome.revision_number, 2);
    assert_eq!(replay_outcome.version_count, 2);
    assert_eq!(fx.workspace.snapshot().await.revisions.len(), 2);
    assert_eq!(seam_record_files(&fx.workspace).len(), 1);
    assert_eq!(fs::read(&record_path).expect("record bytes"), record_bytes);

    // Same request_id with different content is a structured conflict with zero writes.
    let conflicting = request_json(
        &fx,
        "idxR",
        "v1",
        "req-1",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let conflict = post_json(&fx.router, PORT, &edits_path(fx.project_id), &conflicting).await;
    let value = assert_structured_error(
        &conflict,
        StatusCode::CONFLICT,
        "conflict",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["request_id"], "req-1");
    assert_eq!(project_bytes(&fx.workspace), project_after_commit);
    assert_eq!(fs::read(&record_path).expect("record bytes"), record_bytes);
    assert_eq!(fx.workspace.snapshot().await.revisions.len(), 2);
}

#[tokio::test]
async fn submit_http_rejects_invalid_batches_stale_locked_and_missing_indexes_with_zero_writes() {
    let fx = Fixture::new("HTTP 提交错误").await;
    for registration_body in [
        default_registration(&fx),
        registration(&fx, "idxLocked", "v1", true, Some("v1")),
    ] {
        let response = post_json(
            &fx.router,
            PORT,
            &indexes_path(fx.project_id),
            &registration_body,
        )
        .await;
        assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    }
    let stale_timing = registration(&fx, "idxStaleTiming", "v1", false, Some("v2"));
    let response = post_json(&fx.router, PORT, &indexes_path(fx.project_id), &stale_timing).await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    assert_eq!(response.json()["stale"], true);

    let baseline = project_bytes(&fx.workspace);
    let edit_path = edits_path(fx.project_id);

    // Invalid JSON / duplicate JSON keys.
    let response = post_raw(&fx.router, PORT, &edit_path, "{bad").await;
    let value = assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "invalid_request",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "invalid_json");

    let compact = valid_request(&fx, "req-dup").to_string();
    let duplicate = format!(
        r#"{{"request_id":"req-other",{}"#,
        &compact[1..]
    );
    let response = post_raw(&fx.router, PORT, &edit_path, &duplicate).await;
    let value = assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "invalid_request",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "duplicate_json_key");

    // Wrapper is rejected, not unwrapped.
    let response = post_json(
        &fx.router,
        PORT,
        &edit_path,
        &json!({"request": valid_request(&fx, "req-wrap")}),
    )
    .await;
    let value = assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "invalid_request",
        &fx.workspace,
    );
    assert_eq!(value["error"]["speech_error"]["code"], "unknown_field");

    // Extra root field.
    let mut extra_root = valid_request(&fx, "req-extra");
    extra_root["extra"] = json!(true);
    let response = post_json(&fx.router, PORT, &edit_path, &extra_root).await;
    let value = assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "invalid_request",
        &fx.workspace,
    );
    assert_eq!(value["error"]["speech_error"]["code"], "unknown_field");

    // Hand-calculated timing field is rejected by T29-A parse.
    let mut manual = valid_request(&fx, "req-manual");
    manual["edits"][0]["start_frame"] = json!(5);
    let response = post_json(&fx.router, PORT, &edit_path, &manual).await;
    let value = assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "invalid_request",
        &fx.workspace,
    );
    assert_eq!(value["error"]["speech_error"]["code"], "unknown_field");
    assert_eq!(value["error"]["speech_error"]["context"]["manual_or_low_level"], true);

    // Unknown word.
    let unknown_word = request_json(
        &fx,
        "idxR",
        "v1",
        "req-unknown-word",
        json!([{"op": "remove_words", "clip": "c1", "first": "nope", "last_inclusive": "w1"}]),
    );
    let response = post_json(&fx.router, PORT, &edit_path, &unknown_word).await;
    let value = assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "invalid_request",
        &fx.workspace,
    );
    assert_eq!(value["error"]["speech_error"]["code"], "unknown_word");

    // Overlapping intents.
    let overlapping = request_json(
        &fx,
        "idxR",
        "v1",
        "req-overlap",
        json!([
            {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"},
            {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}
        ]),
    );
    let response = post_json(&fx.router, PORT, &edit_path, &overlapping).await;
    let value = assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "invalid_request",
        &fx.workspace,
    );
    assert_eq!(value["error"]["speech_error"]["code"], "overlapping_intent");

    // Unsupported schema.
    let mut wrong_schema = valid_request(&fx, "req-schema");
    wrong_schema["schema"] = json!("cutline.speech.v2");
    let response = post_json(&fx.router, PORT, &edit_path, &wrong_schema).await;
    let value = assert_structured_error(
        &response,
        StatusCode::BAD_REQUEST,
        "invalid_request",
        &fx.workspace,
    );
    assert_eq!(value["error"]["speech_error"]["code"], "unsupported_schema");

    // Missing index snapshot.
    let missing_index = request_json(
        &fx,
        "idxMissing",
        "v1",
        "req-missing-index",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let response = post_json(&fx.router, PORT, &edit_path, &missing_index).await;
    let value = assert_structured_error(
        &response,
        StatusCode::NOT_FOUND,
        "unknown_snapshot",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "unknown_snapshot");

    // Locked protected word rejects the whole batch.
    let locked = request_json(
        &fx,
        "idxLocked",
        "v1",
        "req-locked",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let response = post_json(&fx.router, PORT, &edit_path, &locked).await;
    let value = assert_structured_error(
        &response,
        StatusCode::CONFLICT,
        "locked_region",
        &fx.workspace,
    );
    assert_eq!(value["error"]["speech_error"]["code"], "locked_region");

    // Request expected_revision disagrees with the snapshot.
    let revision_mismatch = request_json(
        &fx,
        "idxR",
        "v2",
        "req-wrong-rev",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let response = post_json(&fx.router, PORT, &edit_path, &revision_mismatch).await;
    let value = assert_structured_error(
        &response,
        StatusCode::CONFLICT,
        "stale_revision",
        &fx.workspace,
    );
    assert_eq!(value["error"]["speech_error"]["code"], "revision_mismatch");

    // Stale timing snapshot.
    let stale_snapshot = request_json(
        &fx,
        "idxStaleTiming",
        "v1",
        "req-stale-snapshot",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let response = post_json(&fx.router, PORT, &edit_path, &stale_snapshot).await;
    let value = assert_structured_error(
        &response,
        StatusCode::CONFLICT,
        "stale_snapshot",
        &fx.workspace,
    );
    assert_eq!(value["error"]["speech_error"]["code"], "stale_snapshot");

    // Every rejected request above is zero-write.
    assert_eq!(project_bytes(&fx.workspace), baseline);
    assert_eq!(fx.workspace.snapshot().await.revisions.len(), 1);
    assert!(seam_record_files(&fx.workspace).is_empty());
    let index_files = fs::read_dir(fx.workspace.dir.join(SPEECH_INDEX_DIR))
        .expect("index dir")
        .filter_map(Result::ok)
        .count();
    assert_eq!(index_files, 3, "rejected edits must not write index files");

    // Commit v2, then a fresh request still based on v1 is stale with zero writes.
    let first = post_json(
        &fx.router,
        PORT,
        &edit_path,
        &request_json(
            &fx,
            "idxR",
            "v1",
            "req-commit",
            json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
        ),
    )
    .await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text());
    let first_outcome: SpeechSubmitOutcome =
        serde_json::from_value(first.json()).expect("strict first outcome");
    assert_eq!(first_outcome.revision_number, 2);
    let committed_bytes = project_bytes(&fx.workspace);
    assert_eq!(seam_record_files(&fx.workspace).len(), 1);

    let stale_parent = request_json(
        &fx,
        "idxR",
        "v1",
        "req-stale-parent",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let response = post_json(&fx.router, PORT, &edit_path, &stale_parent).await;
    let value = assert_structured_error(
        &response,
        StatusCode::CONFLICT,
        "stale_revision",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "parent_conflict");
    assert_eq!(project_bytes(&fx.workspace), committed_bytes);
    assert_eq!(fx.workspace.snapshot().await.revisions.len(), 2);
    assert_eq!(seam_record_files(&fx.workspace).len(), 1);
}

#[tokio::test]
async fn seam_record_repair_corruption_and_reopen_persistence_via_http() {
    let fx = Fixture::new("HTTP 接缝恢复").await;
    let registered = post_json(
        &fx.router,
        PORT,
        &indexes_path(fx.project_id),
        &default_registration(&fx),
    )
    .await;
    assert_eq!(registered.status, StatusCode::CREATED, "{}", registered.text());

    let request = request_json(&fx, "idxR", "v1", "req-recover", valid_edits());
    let first = post_json(&fx.router, PORT, &edits_path(fx.project_id), &request).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text());
    let outcome: SpeechSubmitOutcome =
        serde_json::from_value(first.json()).expect("strict outcome");
    let revision_id = outcome.revision_id;
    let record_path = speech_revision_record_path(&fx.workspace, revision_id);
    assert!(record_path.is_file());
    let project_after = project_bytes(&fx.workspace);

    // Deleting the seam record and replaying the same request repairs it.
    fs::remove_file(&record_path).expect("delete seam record");
    let repaired = post_json(&fx.router, PORT, &edits_path(fx.project_id), &request).await;
    assert_eq!(repaired.status, StatusCode::OK, "{}", repaired.text());
    assert_no_leaks(&repaired.text(), &fx.workspace);
    let repaired_outcome: SpeechSubmitOutcome =
        serde_json::from_value(repaired.json()).expect("strict repaired outcome");
    assert!(repaired_outcome.replayed);
    assert!(repaired_outcome.seams_repaired);
    assert_eq!(repaired_outcome.revision_id, revision_id);
    assert_eq!(repaired_outcome.version_count, 2);
    assert!(record_path.is_file());
    assert_eq!(project_bytes(&fx.workspace), project_after);
    assert_eq!(fx.workspace.snapshot().await.revisions.len(), 2);
    assert_eq!(seam_record_files(&fx.workspace).len(), 1);
    let restored_bytes = fs::read(&record_path).expect("restored record bytes");

    // Truncated/corrupt seam record: GET returns 500, replay does not overwrite.
    fs::write(&record_path, b"{truncated").expect("truncate seam record");
    let corrupt_get = get(&fx.router, PORT, &records_path(fx.project_id, "v2")).await;
    let value = assert_structured_error(
        &corrupt_get,
        StatusCode::INTERNAL_SERVER_ERROR,
        "corrupt_record",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "invalid_json");
    let corrupt_replay = post_json(&fx.router, PORT, &edits_path(fx.project_id), &request).await;
    let value = assert_structured_error(
        &corrupt_replay,
        StatusCode::INTERNAL_SERVER_ERROR,
        "corrupt_record",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["committed"], true);
    assert_eq!(fs::read(&record_path).expect("corrupt bytes"), b"{truncated");
    assert_eq!(fx.workspace.snapshot().await.revisions.len(), 2);

    // Valid JSON with a bad checksum is rejected on read and not overwritten.
    let mut tampered: Value = serde_json::from_slice(&restored_bytes).expect("record json");
    tampered["checksum"] = json!("0".repeat(64));
    let tampered_bytes = serde_json::to_vec_pretty(&tampered).expect("tampered record");
    fs::write(&record_path, &tampered_bytes).expect("write tampered record");
    let tampered_get = get(&fx.router, PORT, &records_path(fx.project_id, "v2")).await;
    let value = assert_structured_error(
        &tampered_get,
        StatusCode::INTERNAL_SERVER_ERROR,
        "corrupt_record",
        &fx.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "checksum_mismatch");
    assert_eq!(fs::read(&record_path).expect("tampered bytes"), tampered_bytes);

    // Restore the valid record, reopen Store and read records via HTTP again.
    fs::write(&record_path, &restored_bytes).expect("restore valid record");
    let record_before: SpeechRevisionRecord =
        serde_json::from_slice(&restored_bytes).expect("parse restored record");
    let fx = fx.reopen().await;
    assert_eq!(project_bytes(&fx.workspace), project_after);
    assert_eq!(fx.workspace.snapshot().await.revisions.len(), 2);
    assert_eq!(fx.workspace.snapshot().await.current, Some(revision_id));

    let after_reopen = get(&fx.router, PORT, &records_path(fx.project_id, "v2")).await;
    assert_eq!(after_reopen.status, StatusCode::OK, "{}", after_reopen.text());
    assert_no_leaks(&after_reopen.text(), &fx.workspace);
    let record_after: SpeechRevisionRecord =
        serde_json::from_value(after_reopen.json()).expect("strict record after reopen");
    assert_eq!(record_after, record_before);
    let after_reopen_uuid = get(
        &fx.router,
        PORT,
        &records_path(fx.project_id, &revision_id.to_string()),
    )
    .await;
    assert_eq!(after_reopen_uuid.status, StatusCode::OK);
    assert_eq!(after_reopen_uuid.body, after_reopen.body);
    assert_eq!(project_bytes(&fx.workspace), project_after);
    assert_eq!(fs::read(&record_path).expect("record bytes"), restored_bytes);
    let loaded = load_revision_speech_records(&fx.workspace, revision_id)
        .expect("load record")
        .expect("record present");
    assert_eq!(loaded, record_before);
}

#[tokio::test]
async fn concurrent_http_same_request_commits_once_and_replays() {
    let fx = Fixture::new("HTTP 同号并发").await;
    let registered = post_json(
        &fx.router,
        PORT,
        &indexes_path(fx.project_id),
        &default_registration(&fx),
    )
    .await;
    assert_eq!(registered.status, StatusCode::CREATED, "{}", registered.text());

    let request = request_json(
        &fx,
        "idxR",
        "v1",
        "req-same-concurrent",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let path = edits_path(fx.project_id);
    let (left, right) = tokio::join!(
        post_json(&fx.router, PORT, &path, &request),
        post_json(&fx.router, PORT, &path, &request),
    );
    assert!(left.status.is_success(), "left body={}", left.text());
    assert!(right.status.is_success(), "right body={}", right.text());
    assert_no_leaks(&left.text(), &fx.workspace);
    assert_no_leaks(&right.text(), &fx.workspace);
    let mut statuses = vec![left.status.as_u16(), right.status.as_u16()];
    statuses.sort_unstable();
    assert_eq!(statuses, vec![200, 201], "one commit and one replay expected");

    let left_outcome: SpeechSubmitOutcome =
        serde_json::from_value(left.json()).expect("left outcome");
    let right_outcome: SpeechSubmitOutcome =
        serde_json::from_value(right.json()).expect("right outcome");
    assert_eq!(left_outcome.revision_id, right_outcome.revision_id);
    assert_eq!(left_outcome.revision_number, 2);
    assert_eq!(right_outcome.revision_number, 2);
    assert_ne!(left_outcome.replayed, right_outcome.replayed);
    assert_eq!(left_outcome.version_count, 2);
    assert_eq!(right_outcome.version_count, 2);
    assert_eq!(fx.workspace.snapshot().await.revisions.len(), 2);
    assert_eq!(seam_record_files(&fx.workspace).len(), 1);

    let records = get(
        &fx.router,
        PORT,
        &records_path(fx.project_id, &left_outcome.revision_id.to_string()),
    )
    .await;
    assert_eq!(records.status, StatusCode::OK, "{}", records.text());
    let record: SpeechRevisionRecord =
        serde_json::from_value(records.json()).expect("strict record JSON");
    assert_eq!(record.request_id, "req-same-concurrent");
    assert_eq!(record.revision_id, left_outcome.revision_id);
}

#[tokio::test]
async fn concurrent_http_same_parent_and_writer_busy_are_structured_and_safe() {
    let fx = Fixture::new("HTTP 同父并发").await;
    let registered = post_json(
        &fx.router,
        PORT,
        &indexes_path(fx.project_id),
        &default_registration(&fx),
    )
    .await;
    assert_eq!(registered.status, StatusCode::CREATED, "{}", registered.text());

    let request_a = request_json(
        &fx,
        "idxR",
        "v1",
        "req-a",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let request_b = request_json(
        &fx,
        "idxR",
        "v1",
        "req-b",
        json!([{"op": "restore_pause", "join": "j2", "amount": "one_breath"}]),
    );
    let path = edits_path(fx.project_id);
    let baseline = project_bytes(&fx.workspace);
    let (left, right) = tokio::join!(
        post_json(&fx.router, PORT, &path, &request_a),
        post_json(&fx.router, PORT, &path, &request_b),
    );
    let (winner, loser) = if left.status == StatusCode::CREATED {
        (left, right)
    } else if right.status == StatusCode::CREATED {
        (right, left)
    } else {
        panic!(
            "one same-parent request must commit: left={} {} / right={} {}",
            left.status,
            left.text(),
            right.status,
            right.text()
        );
    };
    assert_eq!(winner.status, StatusCode::CREATED, "{}", winner.text());
    assert_no_leaks(&winner.text(), &fx.workspace);
    let winner_outcome: SpeechSubmitOutcome =
        serde_json::from_value(winner.json()).expect("winner outcome");
    assert_eq!(winner_outcome.revision_number, 2);
    assert_eq!(winner_outcome.version_count, 2);
    let loser_value = assert_structured_error(
        &loser,
        StatusCode::CONFLICT,
        "stale_revision",
        &fx.workspace,
    );
    assert_eq!(loser_value["error"]["context"]["reason"], "parent_conflict");
    assert_eq!(fx.workspace.snapshot().await.revisions.len(), 2);
    assert_eq!(seam_record_files(&fx.workspace).len(), 1);
    assert_ne!(project_bytes(&fx.workspace), baseline);
    let winner_records = get(
        &fx.router,
        PORT,
        &records_path(fx.project_id, &winner_outcome.revision_id.to_string()),
    )
    .await;
    assert_eq!(winner_records.status, StatusCode::OK, "{}", winner_records.text());

    // Busy writer lock maps to structured store_locked (409) with zero writes.
    let fx_busy = Fixture::new("HTTP 写入锁").await;
    let registered = post_json(
        &fx_busy.router,
        PORT,
        &indexes_path(fx_busy.project_id),
        &default_registration(&fx_busy),
    )
    .await;
    assert_eq!(registered.status, StatusCode::CREATED, "{}", registered.text());
    let busy_path = edits_path(fx_busy.project_id);
    let busy_request = request_json(
        &fx_busy,
        "idxR",
        "v1",
        "req-busy",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let baseline = project_bytes(&fx_busy.workspace);
    let guard = fx_busy.workspace.acquire().expect("hold writer guard");
    let busy = post_json(&fx_busy.router, PORT, &busy_path, &busy_request).await;
    let value = assert_structured_error(
        &busy,
        StatusCode::CONFLICT,
        "store_locked",
        &fx_busy.workspace,
    );
    assert_eq!(value["error"]["context"]["reason"], "writer_busy");
    assert_eq!(project_bytes(&fx_busy.workspace), baseline);
    assert_eq!(fx_busy.workspace.snapshot().await.revisions.len(), 1);
    assert!(seam_record_files(&fx_busy.workspace).is_empty());
    drop(guard);

    let retried = post_json(&fx_busy.router, PORT, &busy_path, &busy_request).await;
    assert_eq!(retried.status, StatusCode::CREATED, "{}", retried.text());
    let retried_outcome: SpeechSubmitOutcome =
        serde_json::from_value(retried.json()).expect("retried outcome");
    assert_eq!(retried_outcome.revision_number, 2);
    assert_eq!(fx_busy.workspace.snapshot().await.revisions.len(), 2);
    let record = get(
        &fx_busy.router,
        PORT,
        &records_path(fx_busy.project_id, "v2"),
    )
    .await;
    assert_eq!(record.status, StatusCode::OK, "{}", record.text());
}
