//! C05 HTTP API acceptance tests: version-bound seam review, audition
//! references, safe correction trial, preview retry, local auth and redaction.
//!
//! All fixtures use isolated tempdir Store/Workspace with real FFmpeg-generated
//! synthetic media (no network, no external model, no real user media).

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use cutline::{
    agent::Provider,
    api,
    application::{
        edit::{submit_edit_with_options, EditExecutionOptions},
        speech::{
            parse_speech_index_registration_body, register_speech_index, submit_speech_edit_value,
            SpeechSubmitOutcome,
        },
    },
    audio::Mix,
    media::{EngineStatus, Engines},
    preview_tasks::worker::{generate_preview, stage_revision, PreviewWorker},
    project::{Asset, Clip, PreviewError, Revision, Status, Turn},
    store::{Store, Workspace},
    time::Rate,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

const PORT: u16 = 43_917;

struct Fx {
    _temp: TempDir,
    data_dir: PathBuf,
    workspace: Arc<Workspace>,
    app: Arc<api::App>,
    router: Router,
    project_id: Uuid,
    asset_id: Uuid,
    base_revision_id: Uuid,
    base_clip_id: Uuid,
    has_audio: bool,
}

impl Fx {
    async fn new(name: &str, words: &[(i64, i64)]) -> Self {
        Self::new_with_audio(name, words, true).await
    }

    async fn new_with_audio(name: &str, words: &[(i64, i64)], has_audio: bool) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let data_dir = temp.path().join("data");
        let store = Store::open(&data_dir).expect("open store");
        let created = store.create(name.into()).await.expect("create project");
        let project_id = created.id;
        let workspace = store.get(project_id).await.expect("workspace");
        let asset_id = Uuid::new_v4();
        let media_dir = workspace.dir.join("media");
        fs::create_dir_all(&media_dir).expect("media dir");
        if has_audio {
            let source = temp.path().join("source.mp4");
            make_source_media(&source);
            fs::copy(&source, media_dir.join(format!("{asset_id}.mp4"))).expect("copy media");
        } else {
            let source = temp.path().join("video-only.mp4");
            make_video_only_media(&source);
            fs::copy(&source, media_dir.join(format!("{asset_id}.mp4"))).expect("copy media");
        }
        let asset = Asset {
            id: asset_id,
            name: "clip.mp4".into(),
            extension: "mp4".into(),
            width: 160,
            height: 90,
            frames: 200,
            has_audio,
            cuts: Vec::new(),
            samples: Vec::new(),
            external_path: None,
            workspace_rel: None,
        };
        let base_clip_id = Uuid::new_v4();
        let base_revision_id = Uuid::new_v4();
        let revision = Revision {
            id: base_revision_id,
            number: 1,
            parent: None,
            actor: "test".into(),
            turn_id: Uuid::new_v4(),
            clips: vec![Clip {
                id: base_clip_id,
                asset_id,
                in_frame: 0,
                out_frame: 200,
                start_frame: 0,
                scale: 1.0,
                focus_x: 50,
                focus_y: 50,
                speed: 1.0,
                gain_db: 0.0,
                transition_in: None,
            }],
            rate: rate25(),
            width: 160,
            height: 90,
            frames: 200,
            focus_frame: 0,
            mix: Mix::default(),
            overlays: Vec::new(),
            captions: Vec::new(),
        };
        workspace
            .update(|project| {
                project.rate = Some(rate25());
                project.assets = vec![asset];
                project.revisions = vec![revision];
                project.current = Some(base_revision_id);
                Ok(())
            })
            .await
            .expect("seed project");
        let pid = project_id.to_string();
        let snapshot_clips = vec![json!({
            "id": "c1",
            "sentences": [{
                "id": "s1",
                "words": words.iter().enumerate().map(|(index, _)| {
                    json!({"id": format!("w{}", index + 1)})
                }).collect::<Vec<_>>()
            }]
        })];
        let timing_clips = vec![json!({
            "id": "c1",
            "source_id": "assetA",
            "source_in_frame": 0,
            "source_out_frame": 200,
            "speed": 1.0,
            "timeline_start_frame": 0,
            "timeline_end_frame": 200,
            "sentences": [{
                "id": "s1",
                "words": words.iter().enumerate().map(|(index, (start, end))| {
                    json!({
                        "id": format!("w{}", index + 1),
                        "source_start_frame": start,
                        "source_end_frame": end,
                        "timeline_start_frame": start,
                        "timeline_end_frame": end,
                    })
                }).collect::<Vec<_>>()
            }]
        })];
        let registration = json!({
            "snapshot": {
                "snapshot_id": "idx-v1",
                "project_id": pid,
                "revision_id": "v1",
                "clips": snapshot_clips,
                "joins": [],
                "shots": []
            },
            "timing": {
                "snapshot_id": "idx-v1",
                "project_id": pid,
                "revision_id": "v1",
                "current_revision_id": "v1",
                "rate": {"num": 25, "den": 1},
                "clips": timing_clips,
                "joins": [],
                "shots": []
            },
            "asset_map": {"assetA": asset_id}
        });
        let registration = parse_speech_index_registration_body(
            &serde_json::to_vec(&registration).expect("registration json"),
        )
        .expect("parse registration");
        let current = workspace.snapshot().await;
        register_speech_index(&workspace, &current, registration).expect("register index");
        let app = Arc::new(test_app(store));
        let router = api::routes(app.clone(), PORT);
        Self {
            _temp: temp,
            data_dir,
            workspace,
            app,
            router,
            project_id,
            asset_id,
            base_revision_id,
            base_clip_id,
            has_audio,
        }
    }

    async fn submit_edits(&self, request_id: &str, edits: Value) -> SpeechSubmitOutcome {
        let request = json!({
            "schema": "cutline.speech.v1",
            "project_id": self.project_id.to_string(),
            "expected_revision": "v1",
            "index_snapshot": "idx-v1",
            "request_id": request_id,
            "edits": edits,
        });
        submit_speech_edit_value(&self.workspace, &request)
            .await
            .unwrap_or_else(|error| panic!("submit speech edit: {error}"))
    }

    async fn remove_word(&self, request_id: &str, word: &str) -> SpeechSubmitOutcome {
        self.submit_edits(
            request_id,
            json!([{"op": "remove_words", "clip": "c1", "first": word, "last_inclusive": word}]),
        )
        .await
    }

    async fn project_bytes(&self) -> Vec<u8> {
        fs::read(self.workspace.dir.join("project.json")).expect("project.json")
    }

    async fn version_count(&self) -> usize {
        self.workspace.snapshot().await.revisions.len()
    }
}

fn test_app(store: Store) -> api::App {
    let provider = Provider::from_env().expect("provider");
    api::App {
        store,
        engines: Engines::from_env(),
        health: EngineStatus {
            filmcraft: false,
            ffmpeg: true,
            ffprobe: true,
        },
        provider: tokio::sync::RwLock::new(provider),
        pi: None,
    }
}

fn rate25() -> Rate {
    Rate { num: 25, den: 1 }
}

fn make_source_media(path: &Path) {
    let output = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=25:duration=8",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=8",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(path)
        .output()
        .expect("spawn ffmpeg");
    assert!(
        output.status.success(),
        "ffmpeg source failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn make_video_only_media(path: &Path) {
    let output = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=25:duration=8",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-an",
        ])
        .arg(path)
        .output()
        .expect("spawn ffmpeg");
    assert!(
        output.status.success(),
        "ffmpeg video-only failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

struct Resp {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Vec<u8>,
}

impl Resp {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

async fn send(router: &Router, request: Request<Body>) -> Resp {
    let response = router.clone().oneshot(request).await.expect("router request");
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body bytes")
        .to_vec();
    Resp { status, headers, body }
}

async fn get_local(router: &Router, path: &str) -> Resp {
    let request = Request::builder()
        .method("GET")
        .uri(path)
        .header(header::HOST, format!("127.0.0.1:{PORT}"))
        .body(Body::empty())
        .expect("build GET");
    send(router, request).await
}

async fn post_local(router: &Router, path: &str, body: &Value) -> Resp {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::HOST, format!("127.0.0.1:{PORT}"))
        .header("x-cutline-client", "local")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("build POST");
    send(router, request).await
}

fn assert_no_leaks(text: &str, fx: &Fx) {
    let workspace_text = fx.workspace.dir.to_string_lossy();
    assert!(!text.contains(workspace_text.as_ref()), "leaked workspace path: {text}");
    assert!(!text.contains(fx.workspace.session_token()), "leaked token: {text}");
    assert!(!text.contains(&fx.data_dir.to_string_lossy().to_string()), "leaked data dir: {text}");
    assert!(!text.contains("/media/"), "leaked media path: {text}");
}

fn assert_structured_error(resp: &Resp, status: StatusCode, code: &str, fx: &Fx) -> Value {
    assert_eq!(resp.status, status, "unexpected status body={}", resp.text());
    let text = resp.text();
    assert_no_leaks(&text, fx);
    let value = resp.json();
    assert_eq!(value["ok"], json!(false), "envelope: {value}");
    assert_eq!(value["error"]["code"], json!(code), "envelope: {value}");
    assert!(value["error"]["path"].as_str().is_some_and(|p| !p.is_empty()));
    assert!(value["error"]["message"].as_str().is_some_and(|m| !m.is_empty()));
    assert!(value["error"]["context"].is_object());
    assert!(value["error"]["retryable"].is_boolean());
    value
}

fn seam_ids_from(view: &Value) -> Vec<String> {
    view["automatic_detection"]["seams"]
        .as_array()
        .expect("seams array")
        .iter()
        .map(|seam| seam["seam_id"].as_str().expect("seam id").to_owned())
        .collect()
}

#[tokio::test]
async fn review_report_default_top3_by_id_pagination_empty_and_read_only() {
    let fx = Fx::new(
        "C05 报告",
        &[(20, 30), (50, 60), (80, 90), (110, 120), (140, 150)],
    )
    .await;
    let edits: Vec<Value> = (1..=5)
        .map(|index| {
            json!({
                "op": "remove_words",
                "clip": "c1",
                "first": format!("w{index}"),
                "last_inclusive": format!("w{index}"),
            })
        })
        .collect();
    let submitted = fx.submit_edits("req-five-seams", json!(edits)).await;
    let v2 = submitted.revision_id;
    assert_eq!(submitted.revision_number, 2);
    assert_eq!(submitted.seam_records.len(), 5);
    assert_eq!(fx.version_count().await, 2);
    let bytes_before = fx.project_bytes().await;

    let path = format!("/api/projects/{}/review/revisions/v2/seams", fx.project_id);
    let response = get_local(&fx.router, &path).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert_no_leaks(&response.text(), &fx);
    let view = response.json();
    assert_eq!(view["schema_version"], "cutline.review_seams.v1");
    assert_eq!(view["revision_id"], json!(v2.to_string()));
    assert_eq!(view["revision_number"], 2);
    assert!(view["content_fingerprint"]
        .as_str()
        .is_some_and(|fp| fp.len() == 64));
    assert_eq!(view["manual_judgment"]["fingerprint_status"], "no_prior_review");
    assert_eq!(view["manual_judgment"]["fingerprint_bound"], json!(false));
    assert_eq!(view["manual_judgment"]["content_fingerprint"], view["content_fingerprint"]);
    assert_eq!(view["automatic_detection"]["summary"]["total_seams"], 5);
    assert_eq!(view["pagination"]["offset"], 0);
    assert_eq!(view["pagination"]["limit"], 3);
    assert_eq!(view["pagination"]["returned"], 3);
    assert_eq!(view["pagination"]["total_seams"], 5);
    assert_eq!(view["pagination"]["next_offset"], 3);
    assert_eq!(
        view["pagination"]["sort_order"],
        "risk_desc_score_desc_timeline_asc_seam_id_asc"
    );
    let ids = seam_ids_from(&view);
    assert_eq!(ids.len(), 3);
    assert_eq!(view["automatic_detection"]["ordered_seam_ids"].as_array().unwrap().len(), 5);
    let ordered: Vec<String> = view["automatic_detection"]["ordered_seam_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, ordered[..3]);
    // Stable order repeated query gives byte-identical JSON.
    let again = get_local(&fx.router, &path).await;
    assert_eq!(again.body, response.body);
    // Automatic detection is separate from manual judgment; never auto-approved.
    assert_eq!(view["manual_judgment"]["confirmed_by_human"], json!(false));
    assert_eq!(view["manual_judgment"]["listened"], json!(false));
    assert_eq!(view["manual_judgment"]["status"], "unconfirmed");
    assert_eq!(view["manual_judgment"]["auto_approved"], json!(false));
    assert_eq!(view["manual_judgment"]["approval_separate_from_risk"], json!(true));
    assert!(view["missing_inputs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["code"] == "audio_unavailable"));
    assert!(view["missing_inputs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["code"] == "listening_not_done"));
    assert!(!view["automatic_fixes"].as_array().unwrap().is_empty());
    assert!(view["text_evidence"]
        .as_str()
        .unwrap()
        .contains("top_risks"));
    assert!(view["automatic_detection"]["seams"][0]["risk_factors"].is_array());
    assert!(view["automatic_detection"]["seams"][0]["feasible_fixes"].is_array());

    // Pagination + upper bound.
    let page2 = get_local(
        &fx.router,
        &format!("{path}?offset=3&limit=10"),
    )
    .await;
    assert_eq!(page2.status, StatusCode::OK, "{}", page2.text());
    let page2_json = page2.json();
    assert_eq!(page2_json["pagination"]["returned"], 2);
    assert_eq!(page2_json["pagination"]["next_offset"], Value::Null);
    assert_eq!(seam_ids_from(&page2_json), ordered[3..].to_vec());
    for bad in [
        format!("{path}?limit=0"),
        format!("{path}?limit=101"),
        format!("{path}?offset=1&limit=3&extra=1"),
    ] {
        let resp = get_local(&fx.router, &bad).await;
        assert_structured_error(&resp, StatusCode::BAD_REQUEST, "invalid_request", &fx);
    }

    // By ID: retrieve the 4th seam (beyond default top 3).
    let fourth_id = ordered[3].clone();
    let by_id_path = format!(
        "/api/projects/{}/review/revisions/v2/seams/{fourth_id}",
        fx.project_id
    );
    let by_id = get_local(&fx.router, &by_id_path).await;
    assert_eq!(by_id.status, StatusCode::OK, "{}", by_id.text());
    let by_id_json = by_id.json();
    assert_eq!(by_id_json["automatic_detection"]["seams"].as_array().unwrap().len(), 1);
    assert_eq!(by_id_json["automatic_detection"]["seams"][0]["seam_id"], json!(fourth_id));
    assert_eq!(by_id_json["pagination"]["selected_seam_id"], json!(fourth_id));
    assert_no_leaks(&by_id.text(), &fx);
    let missing = get_local(
        &fx.router,
        &format!("/api/projects/{}/review/revisions/v2/seams/does-not-exist", fx.project_id),
    )
    .await;
    assert_structured_error(&missing, StatusCode::NOT_FOUND, "seam_not_found", &fx);

    // Empty report on v1 (no seam records) is a valid 200 report.
    let empty = get_local(
        &fx.router,
        &format!("/api/projects/{}/review/revisions/v1/seams", fx.project_id),
    )
    .await;
    assert_eq!(empty.status, StatusCode::OK, "{}", empty.text());
    let empty_json = empty.json();
    assert_eq!(empty_json["automatic_detection"]["summary"]["total_seams"], 0);
    assert!(empty_json["automatic_detection"]["seams"].as_array().unwrap().is_empty());
    assert!(empty_json["automatic_detection"]["top_risks"].as_array().unwrap().is_empty());
    assert_eq!(empty_json["pagination"]["returned"], 0);
    assert_eq!(empty_json["manual_judgment"]["confirmed_by_human"], json!(false));

    // Fixed revision required; unknown revision 404 structured.
    let floating = get_local(
        &fx.router,
        &format!("/api/projects/{}/review/revisions/current/seams", fx.project_id),
    )
    .await;
    assert_structured_error(&floating, StatusCode::BAD_REQUEST, "invalid_request", &fx);
    let unknown = get_local(
        &fx.router,
        &format!("/api/projects/{}/review/revisions/v99/seams", fx.project_id),
    )
    .await;
    assert_structured_error(&unknown, StatusCode::NOT_FOUND, "revision_not_found", &fx);

    // Reads never mutate project bytes or version count.
    assert_eq!(fx.project_bytes().await, bytes_before);
    assert_eq!(fx.version_count().await, 2);
    assert!(fx.workspace.snapshot().await.turns.is_empty());
}

#[tokio::test]
async fn review_audition_http_manifest_audio_headers_and_read_only() {
    let fx = Fx::new("C05 HTTP 试听", &[(80, 100)]).await;
    let submitted = fx.remove_word("req-http-audition", "w1").await;
    let v2 = submitted.revision_id;
    let view = get_local(
        &fx.router,
        &format!("/api/projects/{}/review/revisions/v2/seams", fx.project_id),
    )
    .await
    .json();
    let seam_id = seam_ids_from(&view)[0].clone();
    let bytes_before = fx.project_bytes().await;
    let manifest_path = format!(
        "/api/projects/{}/review/revisions/v2/seams/{seam_id}/audition",
        fx.project_id
    );
    let manifest_resp = get_local(&fx.router, &manifest_path).await;
    assert_eq!(manifest_resp.status, StatusCode::OK, "{}", manifest_resp.text());
    assert_no_leaks(&manifest_resp.text(), &fx);
    let manifest = manifest_resp.json();
    assert_eq!(manifest["schema_version"], "cutline.seam_audition.v1");
    assert_eq!(manifest["seam_id"], json!(seam_id));
    assert_eq!(manifest["cache"]["hit"], json!(false));
    assert_eq!(manifest["cache"]["rebuilt"], json!(true));
    assert_eq!(manifest["approval"]["confirmed_by_human"], json!(false));
    assert_eq!(manifest["approval"]["auto_marked"], json!(false));
    let a_url = manifest["a"]["audio_url"].as_str().expect("a url").to_owned();
    let b_url = manifest["b"]["audio_url"].as_str().expect("b url").to_owned();
    assert!(a_url.starts_with('/'), "audio_url must be relative: {a_url}");
    assert!(b_url.starts_with('/'));
    assert_eq!(manifest["a"]["revision_id"], json!(fx.base_revision_id.to_string()));
    assert_eq!(manifest["b"]["revision_id"], json!(v2.to_string()));
    assert_eq!(manifest["a"]["role"], "pre");
    assert_eq!(manifest["b"]["role"], "post");
    assert!(manifest["a"]["window_duration_ms"].as_u64().unwrap() >= 3000);
    assert!(manifest["b"]["window_duration_ms"].as_u64().unwrap() >= 3000);

    // Audio endpoint returns decodable audio with cut marker/fingerprint headers.
    let audio_resp = get_local(&fx.router, &b_url).await;
    assert_eq!(audio_resp.status, StatusCode::OK, "{}", audio_resp.text());
    assert_eq!(
        audio_resp.headers.get(header::CONTENT_TYPE).unwrap(),
        "audio/mp4"
    );
    assert_eq!(
        audio_resp.headers.get("x-cutline-seam-id").unwrap(),
        seam_id.as_str()
    );
    assert_eq!(
        audio_resp.headers.get("x-cutline-revision-id").unwrap(),
        v2.to_string().as_str()
    );
    assert_eq!(audio_resp.headers.get("x-cutline-side").unwrap(), "b");
    let marker: u32 = audio_resp
        .headers
        .get("x-cutline-cut-marker-ms")
        .unwrap()
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(marker > 0);
    assert_eq!(audio_resp.body.len() as u64, manifest["b"]["size_bytes"].as_u64().unwrap());
    assert_eq!(
        audio_resp.headers.get("x-cutline-input-fingerprint").unwrap().to_str().unwrap(),
        manifest["input_fingerprint"].as_str().unwrap()
    );
    let tmp = tempfile::tempdir().unwrap();
    let audio_path = tmp.path().join("b.m4a");
    fs::write(&audio_path, &audio_resp.body).unwrap();
    let decoded = Command::new("ffmpeg")
        .args(["-hide_banner", "-v", "error", "-xerror", "-nostdin", "-i"])
        .arg(&audio_path)
        .args(["-map", "0:a:0", "-f", "null", "-"])
        .output()
        .expect("decode audio");
    assert!(decoded.status.success(), "{}", String::from_utf8_lossy(&decoded.stderr));

    // Second GET is a cache hit and does not rewrite artifacts.
    let cache_dir = fx
        .workspace
        .dir
        .join("review")
        .join("auditions")
        .join(manifest["cache"]["key"].as_str().unwrap());
    let b_path = cache_dir.join("b.m4a");
    let before_meta = fs::metadata(&b_path).unwrap();
    let bytes_after_first = fx.project_bytes().await;
    let second = get_local(&fx.router, &manifest_path).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.text());
    let second_json = second.json();
    assert_eq!(second_json["cache"]["hit"], json!(true));
    assert_eq!(second_json["cache"]["rebuilt"], json!(false));
    let after_meta = fs::metadata(&b_path).unwrap();
    assert_eq!(before_meta.len(), after_meta.len());
    assert_eq!(before_meta.modified().unwrap(), after_meta.modified().unwrap());

    // Unknown seam / invalid side / unknown query are structured errors.
    let missing = get_local(
        &fx.router,
        &format!("/api/projects/{}/review/revisions/v2/seams/no-such-seam/audition", fx.project_id),
    )
    .await;
    assert_structured_error(&missing, StatusCode::NOT_FOUND, "seam_not_found", &fx);
    let bad_side = get_local(
        &fx.router,
        &format!("/api/projects/{}/review/revisions/v2/seams/{seam_id}/audition/c", fx.project_id),
    )
    .await;
    assert_structured_error(&bad_side, StatusCode::BAD_REQUEST, "invalid_request", &fx);
    let bad_query = get_local(
        &fx.router,
        &format!("{manifest_path}?context_ms=abc"),
    )
    .await;
    assert_structured_error(&bad_query, StatusCode::BAD_REQUEST, "invalid_request", &fx);

    // Cache hit is read-only; audition generation never adds versions, never
    // moves current, and never records human approval.
    assert_eq!(fx.project_bytes().await, bytes_after_first);
    assert_eq!(fx.version_count().await, 2);
    assert_eq!(fx.workspace.snapshot().await.current, Some(v2));
    assert!(fx.workspace.snapshot().await.turns.is_empty());
    let _ = bytes_before;
}

#[tokio::test]
async fn review_safe_correction_trial_improves_once_replays_and_blocks_second_attempt() {
    let fx = Fx::new("C05 安全修正", &[(80, 100)]).await;
    let submitted = fx.remove_word("req-trial-base", "w1").await;
    let v2 = submitted.revision_id;
    let view = get_local(
        &fx.router,
        &format!("/api/projects/{}/review/revisions/v2/seams", fx.project_id),
    )
    .await
    .json();
    let seam_id = seam_ids_from(&view)[0].clone();
    assert_eq!(view["automatic_detection"]["seams"][0]["risk_level"], "high");
    let trial_path = format!(
        "/api/projects/{}/review/revisions/v2/seams/{seam_id}/trial",
        fx.project_id
    );
    let request = json!({
        "project_id": fx.project_id.to_string(),
        "expected_revision": "v2",
        "seam_id": seam_id,
        "request_id": "trial-001",
        "candidate": {
            "candidate_id": "restore-1",
            "kind": "restore_removed_range"
        },
        "scope": {
            "approved": true,
            "allowed_candidate_ids": ["restore-1"],
            "max_attempts": 1,
            "max_changed_frames": 100
        }
    });
    let outcome_resp = post_local(&fx.router, &trial_path, &request).await;
    assert_eq!(outcome_resp.status, StatusCode::OK, "{}", outcome_resp.text());
    assert_no_leaks(&outcome_resp.text(), &fx);
    let outcome = outcome_resp.json();
    assert_eq!(outcome["schema_version"], "cutline.review_trial.v1");
    assert_eq!(outcome["replayed"], json!(false));
    assert_eq!(outcome["outcome"], "applied_improved");
    assert_eq!(outcome["committed"], json!(true));
    assert_eq!(outcome["new_version"], json!(true));
    assert_eq!(outcome["rolled_back"], json!(false));
    assert_eq!(outcome["before"]["high_risk_count"], 1);
    assert_eq!(outcome["after"]["high_risk_count"], 0);
    assert_eq!(outcome["before"]["target_seam_present"], json!(true));
    assert_eq!(outcome["after"]["target_seam_present"], json!(false));
    let child = Uuid::parse_str(outcome["child_revision_id"].as_str().unwrap()).unwrap();
    assert_eq!(outcome["child_revision_number"], 3);
    assert_eq!(outcome["version_count"], 3);
    assert_eq!(outcome["current_revision_id"], json!(child.to_string()));
    // Original v2 still exists unchanged in history; new revision has restored frames.
    let project = fx.workspace.snapshot().await;
    assert_eq!(project.revisions.len(), 3);
    assert!(project.revisions.iter().any(|rev| rev.id == v2));
    let v3 = project.revision(child).unwrap();
    assert_eq!(v3.parent, Some(v2));
    assert_eq!(v3.frames, 200);
    // New revision report has no high-risk seam.
    let after_view = get_local(
        &fx.router,
        &format!("/api/projects/{}/review/revisions/v3/seams", fx.project_id),
    )
    .await
    .json();
    assert_eq!(after_view["automatic_detection"]["summary"]["high_risk"], 0);
    // Old fixed revision remains readable and auditionable after v3 exists,
    // without moving current back or adding versions.
    let old_view = get_local(
        &fx.router,
        &format!("/api/projects/{}/review/revisions/v2/seams", fx.project_id),
    )
    .await;
    assert_eq!(old_view.status, StatusCode::OK, "{}", old_view.text());
    assert_eq!(old_view.json()["automatic_detection"]["summary"]["total_seams"], 1);
    let old_audition = get_local(
        &fx.router,
        &format!(
            "/api/projects/{}/review/revisions/v2/seams/{seam_id}/audition",
            fx.project_id
        ),
    )
    .await;
    assert_eq!(old_audition.status, StatusCode::OK, "{}", old_audition.text());
    let old_manifest = old_audition.json();
    assert_eq!(old_manifest["parent_revision_id"], json!(fx.base_revision_id.to_string()));
    assert_eq!(old_manifest["child_revision_id"], json!(v2.to_string()));
    assert_eq!(fx.version_count().await, 3);
    assert_eq!(fx.workspace.snapshot().await.current, Some(child));
    // Durable trial record exists inside logical review/trials only.
    let trial_dir = fx.workspace.dir.join("review").join("trials");
    let record_files: Vec<_> = fs::read_dir(&trial_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".json"))
        .collect();
    assert_eq!(record_files.len(), 1);
    assert!(record_files[0].path().is_file());

    // Canonical UUID expected_revision replay is equivalent to fixed alias "v2".
    let mut uuid_replay_request = request.clone();
    uuid_replay_request["expected_revision"] = json!(v2.to_string());
    let uuid_replay = post_local(&fx.router, &trial_path, &uuid_replay_request).await;
    assert_eq!(uuid_replay.status, StatusCode::OK, "{}", uuid_replay.text());
    let uuid_replay_json = uuid_replay.json();
    assert_eq!(uuid_replay_json["replayed"], json!(true));
    assert_eq!(uuid_replay_json["child_revision_id"], json!(child.to_string()));
    assert_eq!(uuid_replay_json["version_count"], 3);
    assert_eq!(fx.version_count().await, 3);

    // Exact replay: same result, no new version, replayed=true.
    let replay = post_local(&fx.router, &trial_path, &request).await;
    assert_eq!(replay.status, StatusCode::OK, "{}", replay.text());
    let replay_json = replay.json();
    assert_eq!(replay_json["replayed"], json!(true));
    assert_eq!(replay_json["child_revision_id"], json!(child.to_string()));
    assert_eq!(replay_json["version_count"], 3);
    assert_eq!(fx.version_count().await, 3);

    // Same request id with different candidate content -> 409 request_conflict, zero write.
    let mut conflict_request = request.clone();
    conflict_request["candidate"]["candidate_id"] = json!("restore-2");
    conflict_request["scope"]["allowed_candidate_ids"] = json!(["restore-1", "restore-2"]);
    let before_bytes = fx.project_bytes().await;
    let conflict = post_local(&fx.router, &trial_path, &conflict_request).await;
    assert_structured_error(&conflict, StatusCode::CONFLICT, "request_conflict", &fx);
    assert_eq!(fx.project_bytes().await, before_bytes);
    assert_eq!(fx.version_count().await, 3);

    // A second distinct request id for the same seam -> budget exhausted, zero write.
    let mut second = request.clone();
    second["request_id"] = json!("trial-002");
    let second_resp = post_local(&fx.router, &trial_path, &second).await;
    assert_structured_error(&second_resp, StatusCode::CONFLICT, "trial_budget_exhausted", &fx);
    assert_eq!(fx.project_bytes().await, before_bytes);
    assert_eq!(fx.version_count().await, 3);
}

#[tokio::test]
async fn review_trial_rejects_scope_no_improvement_and_lock_conflict_zero_write() {
    // 1) Scope / budget rejections happen before any version or trial record.
    let fx = Fx::new("C05 修正拒绝", &[(80, 100)]).await;
    let submitted = fx.remove_word("req-trial-reject-base", "w1").await;
    let v2 = submitted.revision_id;
    let view = get_local(
        &fx.router,
        &format!("/api/projects/{}/review/revisions/v2/seams", fx.project_id),
    )
    .await
    .json();
    let seam_id = seam_ids_from(&view)[0].clone();
    let path = format!(
        "/api/projects/{}/review/revisions/v2/seams/{seam_id}/trial",
        fx.project_id
    );
    let base = json!({
        "project_id": fx.project_id.to_string(),
        "expected_revision": "v2",
        "seam_id": seam_id,
        "request_id": "trial-reject-1",
        "candidate": {
            "candidate_id": "restore-1",
            "kind": "restore_removed_range"
        },
        "scope": {
            "approved": true,
            "allowed_candidate_ids": ["restore-1"],
            "max_attempts": 1,
            "max_changed_frames": 100
        }
    });
    let before_bytes = fx.project_bytes().await;
    let mut unapproved = base.clone();
    unapproved["scope"]["approved"] = json!(false);
    assert_structured_error(
        &post_local(&fx.router, &path, &unapproved).await,
        StatusCode::BAD_REQUEST,
        "trial_scope_rejected",
        &fx,
    );
    let mut not_allowed = base.clone();
    not_allowed["scope"]["allowed_candidate_ids"] = json!(["other"]);
    assert_structured_error(
        &post_local(&fx.router, &path, &not_allowed).await,
        StatusCode::BAD_REQUEST,
        "trial_scope_rejected",
        &fx,
    );
    let mut two_attempts = base.clone();
    two_attempts["scope"]["max_attempts"] = json!(2);
    assert_structured_error(
        &post_local(&fx.router, &path, &two_attempts).await,
        StatusCode::BAD_REQUEST,
        "trial_scope_rejected",
        &fx,
    );
    let mut zero_budget = base.clone();
    zero_budget["scope"]["max_changed_frames"] = json!(0);
    assert_structured_error(
        &post_local(&fx.router, &path, &zero_budget).await,
        StatusCode::CONFLICT,
        "trial_budget_exhausted",
        &fx,
    );
    let mut too_small_budget = base.clone();
    too_small_budget["scope"]["max_changed_frames"] = json!(5);
    assert_structured_error(
        &post_local(&fx.router, &path, &too_small_budget).await,
        StatusCode::CONFLICT,
        "trial_budget_exhausted",
        &fx,
    );
    // Unknown fields in strict request body are rejected.
    let mut unknown_field = base.clone();
    unknown_field["unexpected"] = json!(true);
    assert_structured_error(
        &post_local(&fx.router, &path, &unknown_field).await,
        StatusCode::BAD_REQUEST,
        "invalid_request",
        &fx,
    );
    assert_eq!(fx.project_bytes().await, before_bytes);
    assert_eq!(fx.version_count().await, 2);
    let trial_dir = fx.workspace.dir.join("review").join("trials");
    let no_records = !trial_dir.exists()
        || fs::read_dir(&trial_dir)
            .unwrap()
            .filter_map(Result::ok)
            .all(|entry| !entry.file_name().to_string_lossy().ends_with(".json"));
    assert!(no_records, "rejected scope must not write a trial record");

    // 2) A partial restore attempt that does not reduce high-risk count is
    // recorded as rejected_no_improvement with zero new version.
    let mut partial = base.clone();
    partial["request_id"] = json!("trial-partial");
    partial["candidate"]["source_range"] = json!({"start_frame": 80, "end_frame": 81});
    let partial_resp = post_local(&fx.router, &path, &partial).await;
    assert_eq!(partial_resp.status, StatusCode::OK, "{}", partial_resp.text());
    let partial_json = partial_resp.json();
    assert_eq!(partial_json["outcome"], "rejected_no_improvement");
    assert_eq!(partial_json["committed"], json!(false));
    assert_eq!(partial_json["new_version"], json!(false));
    assert_eq!(partial_json["version_count"], 2);
    assert_eq!(partial_json["current_revision_id"], json!(v2.to_string()));
    assert_eq!(fx.version_count().await, 2);
    // Only project.json unchanged except trial sidecar; revision/current intact.
    assert_eq!(fx.workspace.snapshot().await.current, Some(v2));

    // 3) Lock conflict via C03 protection API -> structured locked_region with
    // C03 safe fields, zero version write.
    let fx_lock = Fx::new("C05 修正锁", &[(80, 100)]).await;
    let submitted = fx_lock.remove_word("req-trial-lock-base", "w1").await;
    let _v2 = submitted.revision_id;
    let lock_body = json!({
        "project_id": fx_lock.project_id.to_string(),
        "expected_revision": "v2",
        "request_id": "lock-seam-range",
        "object": {"kind": "timeline_range", "start_frame": 80, "end_frame": 90}
    });
    let lock_resp = post_local(
        &fx_lock.router,
        &format!("/api/projects/{}/protections/locks", fx_lock.project_id),
        &lock_body,
    )
    .await;
    assert_eq!(lock_resp.status, StatusCode::CREATED, "{}", lock_resp.text());
    let lock_json = lock_resp.json();
    let lock_id = lock_json["lock_id"].as_str().unwrap().to_owned();
    let view_lock = get_local(
        &fx_lock.router,
        &format!("/api/projects/{}/review/revisions/v2/seams", fx_lock.project_id),
    )
    .await
    .json();
    let seam_lock = seam_ids_from(&view_lock)[0].clone();
    let lock_bytes = fx_lock.project_bytes().await;
    let lock_trial_path = format!(
        "/api/projects/{}/review/revisions/v2/seams/{seam_lock}/trial",
        fx_lock.project_id
    );
    let lock_trial = json!({
        "project_id": fx_lock.project_id.to_string(),
        "expected_revision": "v2",
        "seam_id": seam_lock,
        "request_id": "trial-locked",
        "candidate": {
            "candidate_id": "restore-1",
            "kind": "restore_removed_range"
        },
        "scope": {
            "approved": true,
            "allowed_candidate_ids": ["restore-1"],
            "max_attempts": 1,
            "max_changed_frames": 100
        }
    });
    let lock_denied = post_local(&fx_lock.router, &lock_trial_path, &lock_trial).await;
    let denied = assert_structured_error(
        &lock_denied,
        StatusCode::CONFLICT,
        "locked_region",
        &fx_lock,
    );
    assert_eq!(denied["error"]["context"]["protection_code"], json!("locked_region"));
    assert_eq!(denied["error"]["context"]["retryable"], json!(false));
    let serialized = denied.to_string();
    assert!(!serialized.contains("trial-locked"), "free request text leaked: {serialized}");
    let _ = lock_id;
    assert_eq!(fx_lock.project_bytes().await, lock_bytes);
    assert_eq!(fx_lock.version_count().await, 2);
    let _ = fx_keep_used(&fx, &fx_lock);
}

fn fx_keep_used(fx: &Fx, fx_lock: &Fx) {
    let _ = (&fx.asset_id, fx.base_clip_id, fx.has_audio, &fx.app, &fx_lock.asset_id);
}


#[tokio::test]
async fn review_preview_retry_uses_worker_without_new_version_and_keeps_old_mix_audition() {
    let fx = Fx::new("C05 预览重试", &[(80, 100)]).await;
    let v1 = fx.base_revision_id;
    let retry_path = format!(
        "/api/projects/{}/versions/{v1}/preview/retry",
        fx.project_id
    );
    let first = post_local(&fx.router, &retry_path, &json!({})).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    assert_no_leaks(&first.text(), &fx);
    let first_json = first.json();
    assert_eq!(first_json["schema_version"], "cutline.preview_retry.v1");
    assert_eq!(first_json["revision_id"], json!(v1.to_string()));
    assert_eq!(first_json["state"], "playable");
    assert_eq!(first_json["new_version"], json!(false));
    assert_eq!(first_json["version_count"], 1);
    assert_eq!(first_json["current_revision_id"], json!(v1.to_string()));
    assert!(first_json["preview_changed"].as_bool().unwrap());
    assert!(first_json["preview_url"]
        .as_str()
        .unwrap()
        .ends_with(&format!("/versions/{v1}/video")));
    assert!(first_json.get("video_path").is_none());
    assert_eq!(fx.version_count().await, 1);
    let preview_path = fx.workspace.dir.join("revisions").join(v1.to_string()).join("preview.mp4");
    assert!(preview_path.is_file());

    // Retry when already playable is a read-only observed no-op.
    let project_before = fx.project_bytes().await;
    let second = post_local(&fx.router, &retry_path, &json!({})).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.text());
    let second_json = second.json();
    assert_eq!(second_json["outcome"], "observed");
    assert_eq!(second_json["preview_changed"], json!(false));
    assert_eq!(fx.project_bytes().await, project_before);

    // Create v2; a failed v1 preview retry stays bound to v1 and keeps current=v2.
    let submitted = fx.remove_word("req-preview-retry-v2", "w1").await;
    let v2 = submitted.revision_id;
    assert_eq!(fx.version_count().await, 2);
    assert_eq!(fx.workspace.snapshot().await.current, Some(v2));
    fx.workspace
        .mark_preview_failed(v1, PreviewError::new("render_failed", "注入失败"))
        .await
        .unwrap();
    // Remove the untrusted old file so retry must actually re-render v1.
    fs::remove_file(&preview_path).unwrap();
    let failed_retry = post_local(&fx.router, &retry_path, &json!({})).await;
    assert_eq!(failed_retry.status, StatusCode::OK, "{}", failed_retry.text());
    let failed_json = failed_retry.json();
    assert_eq!(failed_json["state"], "playable");
    assert_eq!(failed_json["revision_id"], json!(v1.to_string()));
    assert_eq!(failed_json["current_revision_id"], json!(v2.to_string()));
    assert_eq!(failed_json["version_count"], 2);
    assert_eq!(fx.version_count().await, 2);
    assert_eq!(fx.workspace.snapshot().await.current, Some(v2));

    // Old mix audition endpoint still works after preview exists.
    let audition_resp = post_local(
        &fx.router,
        &format!("/api/projects/{}/versions/{v1}/audition", fx.project_id),
        &serde_json::to_value(Mix::default()).unwrap(),
    )
    .await;
    assert_eq!(audition_resp.status, StatusCode::OK, "{}", audition_resp.text());
    assert_eq!(
        audition_resp.headers.get(header::CONTENT_TYPE).unwrap(),
        "audio/mp4"
    );
    assert!(!audition_resp.body.is_empty());

    // Fixed revision/unknown errors are structured.
    let floating = post_local(
        &fx.router,
        &format!("/api/projects/{}/versions/current/preview/retry", fx.project_id),
        &json!({}),
    )
    .await;
    assert_structured_error(&floating, StatusCode::BAD_REQUEST, "invalid_request", &fx);
    let unknown = post_local(
        &fx.router,
        &format!("/api/projects/{}/versions/v99/preview/retry", fx.project_id),
        &json!({}),
    )
    .await;
    assert_structured_error(&unknown, StatusCode::NOT_FOUND, "revision_not_found", &fx);
}

#[tokio::test]
async fn review_routes_require_local_auth_and_keep_old_internal_auth_and_plain_routes() {
    let fx = Fx::new("C05 本机鉴权", &[(80, 100)]).await;
    let submitted = fx.remove_word("req-auth-base", "w1").await;
    let _v2 = submitted.revision_id;
    let view = get_local(
        &fx.router,
        &format!("/api/projects/{}/review/revisions/v2/seams", fx.project_id),
    )
    .await
    .json();
    let seam_id = seam_ids_from(&view)[0].clone();
    let trial_path = format!(
        "/api/projects/{}/review/revisions/v2/seams/{seam_id}/trial",
        fx.project_id
    );
    let trial_body = json!({
        "project_id": fx.project_id.to_string(),
        "expected_revision": "v2",
        "seam_id": seam_id,
        "request_id": "auth-trial",
        "candidate": {"candidate_id": "restore-1", "kind": "restore_removed_range"},
        "scope": {"approved": true, "allowed_candidate_ids": ["restore-1"], "max_attempts": 1, "max_changed_frames": 100}
    });
    // POST without X-Cutline-Client: structured 403 JSON on review route.
    let request = Request::builder()
        .method("POST")
        .uri(&trial_path)
        .header(header::HOST, format!("127.0.0.1:{PORT}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(trial_body.to_string()))
        .unwrap();
    let resp = send(&fx.router, request).await;
    let value = assert_structured_error(&resp, StatusCode::FORBIDDEN, "endpoint_unauthorized", &fx);
    assert_eq!(value["error"]["context"]["reason"], "local_endpoint_unauthorized");
    // Wrong Host likewise structured 403.
    let request = Request::builder()
        .method("GET")
        .uri(format!("/api/projects/{}/review/revisions/v2/seams", fx.project_id))
        .header(header::HOST, format!("evil.example:{PORT}"))
        .body(Body::empty())
        .unwrap();
    let resp = send(&fx.router, request).await;
    assert_structured_error(&resp, StatusCode::FORBIDDEN, "endpoint_unauthorized", &fx);
    // Cross-origin POST rejected.
    let request = Request::builder()
        .method("POST")
        .uri(&trial_path)
        .header(header::HOST, format!("127.0.0.1:{PORT}"))
        .header(header::ORIGIN, "http://evil.example")
        .header("x-cutline-client", "local")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(trial_body.to_string()))
        .unwrap();
    let resp = send(&fx.router, request).await;
    assert_structured_error(&resp, StatusCode::FORBIDDEN, "endpoint_unauthorized", &fx);
    // No trial consumed / no version added by unauthorized attempts.
    assert_eq!(fx.version_count().await, 2);

    // Old internal tool route still enforces token + active Pi turn.
    let internal_path = format!("/api/projects/{}/internal/tool", fx.project_id);
    let internal_body = json!({"tool": "inspect_project", "arguments": {"compact": true}}).to_string();
    let request = Request::builder()
        .method("POST")
        .uri(&internal_path)
        .header(header::HOST, format!("127.0.0.1:{PORT}"))
        .header("x-cutline-client", "local")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(internal_body.clone()))
        .unwrap();
    let resp = send(&fx.router, request).await;
    assert_eq!(resp.status, StatusCode::FORBIDDEN);
    // Active turn activates the token; after turn completion the old ticket
    // is inactive and rejected again.
    let token = fx.workspace.session_token().to_owned();
    let turn = Turn::new("鉴权生命周期".into(), None, Some("mock-model".into()));
    let turn_id = turn.id;
    fx.workspace
        .begin(turn, CancellationToken::new())
        .await
        .expect("begin turn");
    let request = Request::builder()
        .method("POST")
        .uri(&internal_path)
        .header(header::HOST, format!("127.0.0.1:{PORT}"))
        .header("x-cutline-client", "local")
        .header("x-cutline-internal-token", token.as_str())
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(internal_body.clone()))
        .unwrap();
    let resp = send(&fx.router, request).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.text());
    fx.workspace.finish(turn_id, Status::Done, None).await;
    let request = Request::builder()
        .method("POST")
        .uri(&internal_path)
        .header(header::HOST, format!("127.0.0.1:{PORT}"))
        .header("x-cutline-client", "local")
        .header("x-cutline-internal-token", token.as_str())
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(internal_body.clone()))
        .unwrap();
    let resp = send(&fx.router, request).await;
    assert_eq!(resp.status, StatusCode::FORBIDDEN);
    assert!(!resp.text().contains(&token));
    assert_eq!(fx.version_count().await, 2);
    // Old route error shape remains `{error: "<message>"}`.
    let old = get_local(&fx.router, &format!("/api/projects/{}", Uuid::new_v4())).await;
    assert_eq!(old.status, StatusCode::NOT_FOUND);
    assert_eq!(old.json(), json!({"error": "找不到该项目"}));
    // Old internal endpoint authorized error still old shape.
    let request = Request::builder()
        .method("POST")
        .uri(&internal_path)
        .header(header::HOST, format!("127.0.0.1:{PORT}"))
        .header("x-cutline-client", "local")
        .header("x-cutline-internal-token", "forged")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"tool": "inspect_project", "arguments": {"compact": true}}).to_string(),
        ))
        .unwrap();
    let resp = send(&fx.router, request).await;
    assert_eq!(resp.status, StatusCode::FORBIDDEN);
    assert_eq!(resp.json()["error"], json!("内部工具令牌无效或当前没有运行中的对话"));
}

#[tokio::test]
async fn review_no_audio_and_missing_media_fail_structured_with_text_evidence() {
    // Revision with no audio at all: report still provides text evidence/missing
    // audio input; audition fails explicitly and creates no fake audio.
    let fx = Fx::new_with_audio("C05 无音频", &[(80, 100)], false).await;
    let submitted = fx.remove_word("req-no-audio-base", "w1").await;
    let _v2 = submitted.revision_id;
    let report_path = format!("/api/projects/{}/review/revisions/v2/seams", fx.project_id);
    let report_resp = get_local(&fx.router, &report_path).await;
    assert_eq!(report_resp.status, StatusCode::OK, "{}", report_resp.text());
    let report = report_resp.json();
    assert!(report["missing_inputs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["code"] == "audio_unavailable"));
    assert!(report["text_evidence"].as_str().unwrap().contains("top_risks"));
    assert!(!report["automatic_detection"]["seams"].as_array().unwrap().is_empty());
    let seam_id = seam_ids_from(&report)[0].clone();
    let audition = get_local(
        &fx.router,
        &format!(
            "/api/projects/{}/review/revisions/v2/seams/{seam_id}/audition",
            fx.project_id
        ),
    )
    .await;
    let error = assert_structured_error(&audition, StatusCode::UNPROCESSABLE_ENTITY, "audition_no_audio", &fx);
    assert_eq!(error["error"]["context"]["reason"], "audition_no_audio");
    assert_eq!(error["error"]["context"]["side"], "a");
    let auditions_dir = fx.workspace.dir.join("review").join("auditions");
    let m4a_count = if auditions_dir.exists() {
        fs::read_dir(&auditions_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".m4a"))
            .count()
    } else {
        0
    };
    assert_eq!(m4a_count, 0);
    assert_eq!(fx.version_count().await, 2);

    // Media missing (source deleted before any preview): structured failure and
    // no half-written artifacts or temp stage directories.
    let fx_missing = Fx::new("C05 缺媒体", &[(80, 100)]).await;
    let submitted = fx_missing.remove_word("req-missing-media-base", "w1").await;
    let _v2 = submitted.revision_id;
    let view = get_local(
        &fx_missing.router,
        &format!("/api/projects/{}/review/revisions/v2/seams", fx_missing.project_id),
    )
    .await
    .json();
    let seam_missing = seam_ids_from(&view)[0].clone();
    let source_path = fx_missing
        .workspace
        .source_path(&fx_missing.workspace.snapshot().await.asset(fx_missing.asset_id).unwrap().clone());
    fs::remove_file(&source_path).unwrap();
    let missing = get_local(
        &fx_missing.router,
        &format!(
            "/api/projects/{}/review/revisions/v2/seams/{seam_missing}/audition",
            fx_missing.project_id
        ),
    )
    .await;
    assert!(
        missing.status == StatusCode::UNPROCESSABLE_ENTITY
            || missing.status == StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        missing.text()
    );
    let missing_json = missing.json();
    assert_eq!(missing_json["ok"], json!(false));
    assert_no_leaks(&missing.text(), &fx_missing);
    let auditions_dir = fx_missing.workspace.dir.join("review").join("auditions");
    if auditions_dir.exists() {
        for entry in fs::read_dir(&auditions_dir).unwrap().filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with(".audition-stage-"), "staging temp leaked: {name}");
            if entry.path().is_dir() {
                assert!(!entry.path().join("a.m4a").exists());
                assert!(!entry.path().join("b.m4a").exists());
                assert!(!entry.path().join("manifest.json").exists());
            }
        }
    }
    assert_eq!(fx_missing.version_count().await, 2);
    let _ = (&fx.app, &fx.asset_id, &fx.base_clip_id, &fx.has_audio);
}

#[tokio::test]
async fn review_old_version_late_preview_result_only_updates_its_own_revision() {
    let fx = Fx::new("C05 迟到预览", &[(80, 100)]).await;
    let v1 = fx.base_revision_id;
    let submitted = fx.remove_word("req-late-v2", "w1").await;
    let v2 = submitted.revision_id;
    assert_eq!(fx.workspace.snapshot().await.current, Some(v2));
    let worker = PreviewWorker::new(fx.workspace.clone());
    let engines = Engines::from_env();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let started_task = started.clone();
    let release_task = release.clone();
    let workspace_task = fx.workspace.clone();
    let v1_task = tokio::spawn(async move {
        let stage_workspace = workspace_task.clone();
        worker
            .generate_with_generator(v1, CancellationToken::new(), move |_handle| {
                let started = started_task.clone();
                let release = release_task.clone();
                let stage_workspace = stage_workspace.clone();
                let engines_task = Engines::from_env();
                async move {
                    started.notify_one();
                    release.notified().await;
                    stage_revision(&engines_task, &stage_workspace, v1)
                        .await
                        .map_err(|error| PreviewError::new("render_failed", error.to_string()))
                }
            })
            .await
            .expect("v1 controlled preview")
    });
    started.notified().await;
    // v2 completes first while v1 is still generating.
    let v2_report = generate_preview(&engines, fx.workspace.clone(), v2)
        .await
        .expect("v2 preview");
    assert!(v2_report.is_playable());
    let v2_path = fx.workspace.revision_dir(v2).join("preview.mp4");
    let v2_bytes_before = fs::read(&v2_path).expect("v2 preview bytes");
    assert!(v2_bytes_before.len() > 0);
    // Release the late v1 result.
    release.notify_one();
    let v1_report = v1_task.await.expect("join v1 preview");
    assert!(v1_report.is_playable());
    let v1_path = fx.workspace.revision_dir(v1).join("preview.mp4");
    assert!(v1_path.is_file());
    assert_eq!(fs::read(&v2_path).unwrap(), v2_bytes_before);
    let project = fx.workspace.snapshot().await;
    assert_eq!(project.revisions.len(), 2);
    assert_eq!(project.current, Some(v2));
    // Review query for fixed v1/v2 remains read-only and bound to each UUID.
    let v1_status = get_local(
        &fx.router,
        &format!("/api/projects/{}/versions/{v1}/preview", fx.project_id),
    )
    .await;
    assert_eq!(v1_status.status, StatusCode::OK, "{}", v1_status.text());
    assert_eq!(v1_status.json()["state"], "playable");
    let v2_status = get_local(
        &fx.router,
        &format!("/api/projects/{}/versions/{v2}/preview", fx.project_id),
    )
    .await;
    assert_eq!(v2_status.status, StatusCode::OK, "{}", v2_status.text());
    assert_eq!(v2_status.json()["state"], "playable");
    // A late preview retry for v1 still targets v1 only.
    let retry = post_local(
        &fx.router,
        &format!("/api/projects/{}/versions/{v1}/preview/retry", fx.project_id),
        &json!({}),
    )
    .await;
    assert_eq!(retry.status, StatusCode::OK, "{}", retry.text());
    assert_eq!(retry.json()["revision_id"], json!(v1.to_string()));
    assert_eq!(retry.json()["outcome"], "observed");
    assert_eq!(retry.json()["current_revision_id"], json!(v2.to_string()));
    assert_eq!(fx.version_count().await, 2);
}

#[tokio::test]
async fn review_http_prior_review_binds_content_fingerprint_and_alias() {
    let fx = Fx::new("C05 HTTP 反馈绑定", &[(80, 100)]).await;
    let v2 = fx.remove_word("req-http-prior-base", "w1").await.revision_id;
    let plain = get_local(
        &fx.router,
        &format!("/api/projects/{}/review/revisions/v2/seams", fx.project_id),
    )
    .await
    .json();
    let fp0 = plain["content_fingerprint"].as_str().expect("fp").to_owned();
    let query_path = format!(
        "/api/projects/{}/review/revisions/v2/seams/query",
        fx.project_id
    );
    let prior_body = |revision: &str, fingerprint: Option<&str>| {
        let mut body = json!({
            "limit": 3,
            "offset": 0,
            "prior_review": {
                "confirmed_by_human": true,
                "human_verified": true,
                "listened": true,
                "real_vote_count": 1,
                "reviewed_revision": revision
            }
        });
        if let Some(fp) = fingerprint {
            body["prior_review_fingerprint"] = json!(fp);
        }
        body
    };
    // Matching alias "v2" + fingerprint confirms.
    let matched = post_local(&fx.router, &query_path, &prior_body("v2", Some(&fp0))).await;
    assert_eq!(matched.status, StatusCode::OK, "{}", matched.text());
    assert_no_leaks(&matched.text(), &fx);
    let matched_json = matched.json();
    assert_eq!(matched_json["manual_judgment"]["confirmed_by_human"], json!(true));
    assert_eq!(matched_json["manual_judgment"]["fingerprint_status"], "matched");
    assert_eq!(matched_json["content_fingerprint"], json!(fp0));
    // Missing fingerprint is stale/unconfirmed.
    let missing = post_local(&fx.router, &query_path, &prior_body(&v2.to_string(), None)).await;
    assert_eq!(missing.status, StatusCode::OK, "{}", missing.text());
    let missing_json = missing.json();
    assert_eq!(missing_json["manual_judgment"]["confirmed_by_human"], json!(false));
    assert_eq!(missing_json["manual_judgment"]["stale"], json!(true));
    assert_eq!(
        missing_json["manual_judgment"]["fingerprint_status"],
        "missing_fingerprint"
    );
    // Unknown fields are rejected.
    let mut unknown = prior_body("v2", Some(&fp0));
    unknown["unexpected"] = json!(true);
    assert_structured_error(
        &post_local(&fx.router, &query_path, &unknown).await,
        StatusCode::BAD_REQUEST,
        "invalid_request",
        &fx,
    );
    // Same revision UUID content mutation invalidates old fingerprint.
    fx.workspace
        .update(|project| {
            let revision = project
                .revisions
                .iter_mut()
                .find(|revision| revision.id == v2)
                .unwrap();
            revision.mix.source_gain_db = -9.0;
            Ok(())
        })
        .await
        .unwrap();
    let stale = post_local(
        &fx.router,
        &query_path,
        &prior_body(&v2.to_string(), Some(&fp0)),
    )
    .await;
    assert_eq!(stale.status, StatusCode::OK, "{}", stale.text());
    let stale_json = stale.json();
    assert_ne!(stale_json["content_fingerprint"], json!(fp0));
    assert_eq!(stale_json["manual_judgment"]["confirmed_by_human"], json!(false));
    assert_eq!(stale_json["manual_judgment"]["stale"], json!(true));
    assert_eq!(
        stale_json["manual_judgment"]["fingerprint_status"],
        "fingerprint_mismatch"
    );
    let new_fp = stale_json["content_fingerprint"].as_str().unwrap();
    let fresh = post_local(
        &fx.router,
        &query_path,
        &prior_body(&v2.to_string(), Some(new_fp)),
    )
    .await;
    assert_eq!(fresh.status, StatusCode::OK, "{}", fresh.text());
    assert_eq!(fresh.json()["manual_judgment"]["confirmed_by_human"], json!(true));
    assert_eq!(fx.version_count().await, 2);
}


#[tokio::test]
async fn review_http_projects_seam_after_unrelated_ordinary_split() {
    let fx = Fx::new("C05 HTTP 后续拆分", &[(80, 100)]).await;
    let v2 = fx.remove_word("req-http-split-base", "w1").await.revision_id;
    let v2_view = get_local(
        &fx.router,
        &format!("/api/projects/{}/review/revisions/v2/seams", fx.project_id),
    )
    .await
    .json();
    let seam_id = seam_ids_from(&v2_view)[0].clone();
    let provider = Provider::from_env().expect("provider");
    let edit = json!({
        "project_id": fx.project_id.to_string(),
        "request_id": "req-http-split-ordinary",
        "expected_revision": v2.to_string(),
        "operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 20}],
        "proof": "none",
        "compact": true,
    });
    let outcome = submit_edit_with_options(
        &fx.workspace,
        &fx.app.engines,
        &provider,
        &edit,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("ordinary edit");
    let v3 = outcome.commit.revision_id;
    let v3_view = get_local(
        &fx.router,
        &format!("/api/projects/{}/review/revisions/v3/seams", fx.project_id),
    )
    .await
    .json();
    assert_eq!(v3_view["automatic_detection"]["summary"]["total_seams"], json!(1));
    let seam = &v3_view["automatic_detection"]["seams"][0];
    assert_eq!(seam["seam_id"], json!(seam_id));
    assert_eq!(seam["timeline_frame"], json!(70));
    assert_eq!(seam["evidence"]["removed_source_range"], json!({"start_frame": 80, "end_frame": 100}));
    assert_eq!(seam["risk_level"], "high");
    let audition = get_local(
        &fx.router,
        &format!(
            "/api/projects/{}/review/revisions/v3/seams/{}/audition",
            fx.project_id, seam_id
        ),
    )
    .await;
    assert_eq!(audition.status, StatusCode::OK, "{}", audition.text());
    let audition_json = audition.json();
    assert_eq!(audition_json["cut_identity"]["parent_seam_frame"], json!(80));
    assert_eq!(audition_json["cut_identity"]["child_seam_frame"], json!(70));
    assert_eq!(audition_json["a"]["revision_id"], json!(fx.base_revision_id.to_string()));
    assert_eq!(audition_json["b"]["revision_id"], json!(v3.to_string()));
    assert_no_leaks(&audition.text(), &fx);

    let trial_body = json!({
        "project_id": fx.project_id.to_string(),
        "expected_revision": v3.to_string(),
        "seam_id": seam_id,
        "request_id": "req-http-split-trial",
        "candidate": {
            "candidate_id": "restore-1",
            "kind": "restore_removed_range"
        },
        "scope": {
            "approved": true,
            "allowed_candidate_ids": ["restore-1"],
            "max_attempts": 1,
            "max_changed_frames": 100
        }
    });
    let trial = post_local(
        &fx.router,
        &format!(
            "/api/projects/{}/review/revisions/v3/seams/{}/trial",
            fx.project_id, seam_id
        ),
        &trial_body,
    )
    .await;
    assert_eq!(trial.status, StatusCode::OK, "{}", trial.text());
    let trial_json = trial.json();
    assert_eq!(trial_json["outcome"], "applied_improved");
    assert_eq!(trial_json["committed"], json!(true));
    assert_eq!(trial_json["version_count"], 4);
    assert_eq!(fx.version_count().await, 4);
    assert_no_leaks(&trial.text(), &fx);
}

#[tokio::test]
async fn review_http_enumerates_multiple_residual_gaps_and_trials_each_id() {
    let fx = Fx::new("C05 HTTP 多残余缺口", &[(80, 100)]).await;
    let v2 = fx.remove_word("req-http-multi-gap-base", "w1").await.revision_id;
    let v2_view = get_local(
        &fx.router,
        &format!("/api/projects/{}/review/revisions/v2/seams", fx.project_id),
    )
    .await
    .json();
    let base_id = seam_ids_from(&v2_view)[0].clone();
    let tail_id = format!("{base_id}-tail");

    let provider = Provider::from_env().expect("provider");
    let edit = json!({
        "project_id": fx.project_id.to_string(),
        "request_id": "req-http-middle-insert",
        "expected_revision": v2.to_string(),
        "operations": [{
            "op": "insert_source",
            "asset_id": fx.asset_id.to_string(),
            "in_frame": 85,
            "out_frame": 95,
            "timeline_frame": 80
        }],
        "proof": "none",
        "compact": true,
    });
    let v3 = submit_edit_with_options(
        &fx.workspace,
        &fx.app.engines,
        &provider,
        &edit,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("middle insert")
    .commit
    .revision_id;

    let page0 = get_local(
        &fx.router,
        &format!(
            "/api/projects/{}/review/revisions/v3/seams?limit=1&offset=0",
            fx.project_id
        ),
    )
    .await
    .json();
    assert_eq!(page0["automatic_detection"]["summary"]["total_seams"], json!(2));
    assert_eq!(page0["pagination"]["returned"], json!(1));
    assert_eq!(page0["pagination"]["next_offset"], json!(1));
    let ordered: Vec<String> = page0["automatic_detection"]["ordered_seam_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ordered.len(), 2);
    assert!(ordered.contains(&base_id));
    assert!(ordered.contains(&tail_id));
    let page1 = get_local(
        &fx.router,
        &format!(
            "/api/projects/{}/review/revisions/v3/seams?limit=1&offset=1",
            fx.project_id
        ),
    )
    .await
    .json();
    assert_eq!(page1["pagination"]["returned"], json!(1));
    assert_eq!(page1["pagination"]["next_offset"], Value::Null);
    let page1_id = seam_ids_from(&page1)[0].clone();
    assert!(ordered.contains(&page1_id));

    let tail_view = get_local(
        &fx.router,
        &format!(
            "/api/projects/{}/review/revisions/v3/seams/{tail_id}",
            fx.project_id
        ),
    )
    .await;
    assert_eq!(tail_view.status, StatusCode::OK, "{}", tail_view.text());
    let tail_json = tail_view.json();
    assert_eq!(tail_json["automatic_detection"]["seams"].as_array().unwrap().len(), 1);
    let tail_seam = &tail_json["automatic_detection"]["seams"][0];
    assert_eq!(tail_seam["seam_id"], json!(tail_id));
    assert_eq!(tail_seam["timeline_frame"], json!(90));
    assert_eq!(
        tail_seam["evidence"]["removed_source_range"],
        json!({"start_frame": 95, "end_frame": 100})
    );
    let tail_audition = get_local(
        &fx.router,
        &format!(
            "/api/projects/{}/review/revisions/v3/seams/{tail_id}/audition",
            fx.project_id
        ),
    )
    .await;
    assert_eq!(tail_audition.status, StatusCode::OK, "{}", tail_audition.text());
    let tail_manifest = tail_audition.json();
    assert_eq!(tail_manifest["seam_id"], json!(tail_id));
    assert_eq!(tail_manifest["cut_identity"]["child_seam_frame"], json!(90));

    let tail_trial = post_local(
        &fx.router,
        &format!(
            "/api/projects/{}/review/revisions/v3/seams/{tail_id}/trial",
            fx.project_id
        ),
        &json!({
            "project_id": fx.project_id.to_string(),
            "expected_revision": v3.to_string(),
            "seam_id": tail_id,
            "request_id": "req-http-tail-trial",
            "candidate": {"candidate_id": "restore-1", "kind": "restore_removed_range"},
            "scope": {
                "approved": true,
                "allowed_candidate_ids": ["restore-1"],
                "max_attempts": 1,
                "max_changed_frames": 100
            }
        }),
    )
    .await;
    assert_eq!(tail_trial.status, StatusCode::OK, "{}", tail_trial.text());
    assert_eq!(tail_trial.json()["outcome"], "applied_improved");
    let v4 = Uuid::parse_str(tail_trial.json()["child_revision_id"].as_str().unwrap()).unwrap();
    let v4_view = get_local(
        &fx.router,
        &format!("/api/projects/{}/review/revisions/v4/seams", fx.project_id),
    )
    .await
    .json();
    assert_eq!(v4_view["automatic_detection"]["summary"]["total_seams"], json!(1));
    let remaining = &v4_view["automatic_detection"]["seams"][0];
    assert_eq!(remaining["seam_id"], json!(base_id));
    assert_eq!(remaining["timeline_frame"], json!(80));
    assert_eq!(
        remaining["evidence"]["removed_source_range"],
        json!({"start_frame": 80, "end_frame": 85})
    );

    let head_trial = post_local(
        &fx.router,
        &format!(
            "/api/projects/{}/review/revisions/v4/seams/{base_id}/trial",
            fx.project_id
        ),
        &json!({
            "project_id": fx.project_id.to_string(),
            "expected_revision": v4.to_string(),
            "seam_id": base_id,
            "request_id": "req-http-head-trial",
            "candidate": {"candidate_id": "restore-1", "kind": "restore_removed_range"},
            "scope": {
                "approved": true,
                "allowed_candidate_ids": ["restore-1"],
                "max_attempts": 1,
                "max_changed_frames": 100
            }
        }),
    )
    .await;
    assert_eq!(head_trial.status, StatusCode::OK, "{}", head_trial.text());
    assert_eq!(head_trial.json()["outcome"], "applied_improved");
    assert_eq!(head_trial.json()["version_count"], 5);
    let v5_view = get_local(
        &fx.router,
        &format!("/api/projects/{}/review/revisions/v5/seams", fx.project_id),
    )
    .await
    .json();
    assert_eq!(v5_view["automatic_detection"]["summary"]["total_seams"], json!(0));
    assert_eq!(fx.version_count().await, 5);
    let _ = v4;
}
