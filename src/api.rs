use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex as StdMutex, OnceLock, Weak},
    time::Duration,
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Multipart, Path, Query, RawQuery, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::AsyncWriteExt,
    sync::{RwLock, watch},
};
use tokio_util::{io::ReaderStream, sync::CancellationToken};
use tower::ServiceExt;
use tower_http::services::ServeFile;
use uuid::Uuid;

use crate::{
    agent::{self, ChatMode, Provider},
    application::speech::{
        SpeechApplicationError, SpeechApplicationErrorCode, SpeechIndexRegistrationOutcome,
        SpeechRevisionRecord, SpeechSubmitOutcome, load_revision_speech_records,
        parse_speech_index_registration_body, parse_speech_request_body, register_speech_index,
        submit_speech_edit_value,
        protection::{
            self, ProtectionError, ProtectionErrorCode, ProtectionLockOutcome,
            ProtectionLockRequest, ProtectionRepairOutcome, ProtectionUnlockOutcome,
            parse_protection_lock_request_bytes,
        },
    },
    audio::{self, Mix, catalog},
    cover::{self, Design, Generation},
    media::{self, EngineStatus, Engines},
    pi::{PiModelsSnapshot, PiRuntime},
    project::{
        self, Canvas, Caption, Edit, FrameSpan, MAX_ASSETS, MixInput, Operation, OverlayInput,
        PreviewState, PreviewStatus, Project, Selection, Transition, Turn,
    },
    render,
    review::{
        self, ReviewError, ReviewErrorCode, RevisionSeamReview, SafeCorrectionTrialOutcome,
        SafeCorrectionTrialRequest, SeamAuditionOutcome, SeamAuditionSideLabel,
    },
    session::transport::owner::{
        OwnerError, WorkspaceLeaseGuard, release_fallback_workspace_owners, workspace_owners_for_api,
    },
    store::{ProjectEntry, Store, Workspace},
    subtitles,
    transcribe,
    workspace_sync,
};

mod appearance;
pub(crate) mod accounts;

const MAX_UPLOAD: usize = 2 * 1024 * 1024 * 1024;

/// One turn owns this proof token for its whole lifetime. The unique
/// workspace writer guard never leaves the turn; T07 receives only a
/// task-local reuse scope that references this live token.
struct TurnWriterHolding {
    turn_id: Uuid,
    /// Always Some while a strong holding exists; taken/dropped in Drop BEFORE
    /// notifying waiters so a woken `/turns` never retries against our own
    /// still-live guard.
    guard: Option<crate::store::TurnWriterGuard>,
    /// Per-turn release signal. `true` means this holding's guard has already
    /// been dropped; other turns/projects have independent channels.
    release: watch::Sender<bool>,
}

impl TurnWriterHolding {
    fn guard(&self) -> &crate::store::TurnWriterGuard {
        self.guard.as_ref().expect("turn writer guard is present while holding lives")
    }
}

impl Drop for TurnWriterHolding {
    fn drop(&mut self) {
        drop(self.guard.take());
        self.release.send_replace(true);
        let mut writers = turn_writers()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        writers.remove(&self.turn_id);
    }
}

/// Live turn writer holdings keyed by turn id (weak refs). The spawned turn
/// task owns the strong Arc until terminal cleanup; an in-flight internal tool
/// task may clone the Arc so the writer stays held until that call returns.
/// Stale entries are removed when the last holding Arc drops.
static TURN_WRITERS: OnceLock<StdMutex<HashMap<Uuid, Weak<TurnWriterHolding>>>> = OnceLock::new();

fn turn_writers() -> &'static StdMutex<HashMap<Uuid, Weak<TurnWriterHolding>>> {
    TURN_WRITERS.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn install_turn_writer(turn_id: Uuid, guard: crate::store::TurnWriterGuard) -> TurnWriterCleanup {
    let holding = Arc::new(TurnWriterHolding {
        turn_id,
        guard: Some(guard),
        release: watch::channel(false).0,
    });
    let mut writers = turn_writers()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    writers.insert(turn_id, Arc::downgrade(&holding));
    TurnWriterCleanup { _holding: holding }
}

fn turn_writer_holding(turn_id: Uuid) -> Option<Arc<TurnWriterHolding>> {
    let writers = turn_writers()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    writers.get(&turn_id).and_then(Weak::upgrade)
}

struct TurnWriterCleanup {
    _holding: Arc<TurnWriterHolding>,
}

/// Wait (bounded, event-driven) for one specific terminal turn's own writer
/// holding to drop. Never waits for other projects/turns or non-turn writers.
async fn wait_for_own_turn_writer_release(holding: Arc<TurnWriterHolding>) {
    let mut release = holding.release.subscribe();
    drop(holding);
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if *release.borrow() {
                break;
            }
            if release.changed().await.is_err() {
                break;
            }
        }
    })
    .await;
}
pub struct App {
    pub store: Store,
    pub engines: Engines,
    pub health: EngineStatus,
    pub provider: RwLock<Provider>,
    pub pi: Option<Arc<PiRuntime>>,
}

impl Drop for App {
    fn drop(&mut self) {
        // Direct in-process App/router test harnesses resolve the shared
        // workspace lease registry lazily without an OwnerServer; release any
        // fallback leases when the App/store is dropped. Live services use the
        // OwnerServer-owned map released during service shutdown instead.
        release_fallback_workspace_owners(self.store.data_dir());
    }
}

fn versioned_index_html() -> &'static str {
    static HTML: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    HTML.get_or_init(|| {
        let raw = include_str!("../web/dist/index.html");
        let mut hash: u64 = 0xcbf29ce484222325;
        for chunk in [
            include_str!("../web/dist/assets/app.js").as_bytes(),
            include_str!("../web/dist/assets/ui.js").as_bytes(),
            include_str!("../web/dist/assets/app.css").as_bytes(),
            include_bytes!("../web/public/favicon.svg").as_slice(),
        ] {
            for &b in chunk {
                hash ^= u64::from(b);
                hash = hash.wrapping_mul(0x100000001b3);
            }
        }
        let tag = format!("{hash:012x}");
        raw.replace("/assets/app.js", &format!("/assets/app.js?v={tag}"))
            .replace("/assets/app.css", &format!("/assets/app.css?v={tag}"))
            .replace("/favicon.svg", &format!("/favicon.svg?v={tag}"))
    })
}

pub fn routes(app: Arc<App>, port: u16) -> Router {
    Router::new()
        .route("/", get(|| async { Html(versioned_index_html()) }))
        .route("/assets/app.js", get(|| async {
            ([("content-type", "text/javascript; charset=utf-8")], include_str!("../web/dist/assets/app.js"))
        }))
        .route("/assets/ui.js", get(|| async {
            ([("content-type", "text/javascript; charset=utf-8")], include_str!("../web/dist/assets/ui.js"))
        }))
        .route("/assets/app.css", get(|| async {
            ([("content-type", "text/css; charset=utf-8")], include_str!("../web/dist/assets/app.css"))
        }))
        .route("/assets/app.woff2", get(|| async {
            ([("content-type", "font/woff2")], include_bytes!("../web/dist/assets/app.woff2").as_slice())
        }))
        .route("/licenses.txt", get(|| async { include_str!("../web/dist/licenses.txt") }))
        .route("/favicon.svg", get(|| async {
            ([("content-type", "image/svg+xml")], include_str!("../web/public/favicon.svg"))
        }))
        .route("/api/status", get(status))
        .route("/api/appearance", get(appearance::load).post(appearance::save))
        .route("/api/models", get(models))
        .route("/api/accounts", post(accounts::update).layer(DefaultBodyLimit::max(8192)))
        .route("/api/codex/models", post(accounts::codex_models))
        .route("/api/model", post(configure))
        .route("/api/fs/list", post(list_fs))
        .route("/api/fs/pick", post(pick_fs))
        .route("/api/projects", get(projects).post(create))
        .route("/api/projects/{id}", get(project))
        .route("/api/projects/{id}/events", get(project_events))
        .route("/api/projects/{id}/internal/tool", post(internal_tool))
        .route("/api/projects/{id}/name", post(rename))
        .route("/api/projects/{id}/workspace", post(manage_workspace))
        .route("/api/projects/{id}/drop", post(import_drop))
        .route("/api/projects/{id}/assets", post(import).layer(DefaultBodyLimit::max(MAX_UPLOAD + 64 * 1024)))
        .route("/api/projects/{id}/assets/{asset}/source", get(source))
        .route("/api/projects/{id}/assets/{asset}/poster", get(poster))
        .route("/api/projects/{id}/assets/{asset}/transcript", get(get_transcript))
        .route("/api/projects/{id}/assets/{asset}/transcribe", post(run_transcribe))
        .route("/api/sounds/search", post(search_sounds))
        .route("/api/projects/{id}/sounds", post(import_sound).layer(DefaultBodyLimit::max(audio::MAX_BYTES + 64 * 1024)))
        .route("/api/projects/{id}/sounds/collect", post(collect_sound))
        .route("/api/projects/{id}/sounds/preview", post(preview_sound))
        .route("/api/projects/{id}/sounds/{sound}", get(sound_file))
        .route("/api/projects/{id}/artwork", post(upload_image).layer(DefaultBodyLimit::max(cover::IMAGE_LIMIT + 64 * 1024)))
        .route("/api/projects/{id}/artwork/generate", post(generate_image))
        .route("/api/projects/{id}/covers/preview", post(cover_preview))
        .route("/api/projects/{id}/covers", post(save_cover))
        .route("/api/projects/{id}/covers/{cover}", get(cover_file))
        .route("/api/projects/{id}/timeline/{kind}/{item}", get(timeline))
        .route("/api/projects/{id}/turns", post(prompt))
        .route("/api/projects/{id}/edits", post(edit))
        .route("/api/projects/{id}/speech/indexes", post(speech_register_index))
        .route("/api/projects/{id}/speech/edits", post(speech_submit_edit))
        .route(
            "/api/projects/{id}/speech/revisions/{version}/records",
            get(speech_revision_records),
        )
        .route("/api/projects/{id}/protections", get(protection_get))
        .route("/api/projects/{id}/protections/locks", post(protection_lock))
        .route("/api/projects/{id}/protections/unlocks", post(protection_unlock))
        .route("/api/projects/{id}/protections/repair", post(protection_repair))
        .route("/api/projects/{id}/turns/{turn}/stop", post(stop))
        .route("/api/projects/{id}/turns/{turn}/approval", post(answer_approval))
        .route("/api/projects/{id}/current", post(activate))
        .route("/api/projects/{id}/versions/{version}/preview", get(version_preview))
        .route("/api/projects/{id}/versions/{version}/video", get(movie))
        .route("/api/projects/{id}/versions/{version}/fcpxml", get(fcpxml))
        .route("/api/projects/{id}/versions/{version}/srt", get(srt))
        .route("/api/projects/{id}/versions/{version}/credits", get(credits))
        .route("/api/projects/{id}/versions/{version}/audition", post(audition))
        .route("/api/projects/{id}/versions/{version}/preview/retry", post(review_preview_retry))
        .route("/api/projects/{id}/review/revisions/{version}/preview/retry", post(review_preview_retry))
        .route("/api/projects/{id}/review/revisions/{version}/seams", get(review_seams))
        .route(
            "/api/projects/{id}/review/revisions/{version}/seams/{seam_id}",
            get(review_seam),
        )
        .route(
            "/api/projects/{id}/review/revisions/{version}/seams/{seam_id}/audition",
            get(review_seam_audition).post(review_seam_audition),
        )
        .route(
            "/api/projects/{id}/review/revisions/{version}/seams/{seam_id}/audition/{side}",
            get(review_seam_audition_audio),
        )
        .route(
            "/api/projects/{id}/review/revisions/{version}/seams/query",
            post(review_seams_query),
        )
        .route(
            "/api/projects/{id}/review/revisions/{version}/seams/{seam_id}/trial",
            post(review_seam_trial),
        )
        .route("/api/projects/{id}/versions/{version}/poster", get(version_poster))
        .layer(middleware::from_fn_with_state(port, local_request))
        .with_state(app)
}

fn is_review_api_path(path: &str) -> bool {
    path.contains("/review/") || path.ends_with("/preview/retry")
}

fn local_forbidden(path: &str) -> Response {
    if is_review_api_path(path) {
        let error = ReviewError::canonical(
            ReviewErrorCode::InvalidRequest,
            "$",
            json!({"reason": "local_endpoint_unauthorized", "retryable": false}),
        );
        let status = StatusCode::FORBIDDEN;
        return (
            status,
            Json(json!({
                "ok": false,
                "error": {
                    "code": "endpoint_unauthorized",
                    "path": error.path,
                    "message": "仅允许本机同源请求",
                    "context": error.context,
                    "retryable": false,
                }
            })),
        )
            .into_response();
    }
    StatusCode::FORBIDDEN.into_response()
}

async fn local_request(State(port): State<u16>, request: Request, next: Next) -> Response {
    let path_for_auth = request.uri().path().to_owned();
    let host = request.headers().get(header::HOST).and_then(|host| host.to_str().ok());
    let local = format!("127.0.0.1:{port}");
    let localhost = format!("localhost:{port}");
    let Some(host) = host.filter(|host| *host == local || *host == localhost) else {
        return local_forbidden(&path_for_auth);
    };
    if request.method() != Method::GET && request.method() != Method::HEAD {
        let same_origin = request.headers().get(header::ORIGIN).is_none_or(|origin| {
            origin.as_bytes() == format!("http://{host}").as_bytes()
        });
        if !same_origin || request.headers().get("x-cutline-client").is_none_or(|value| value != "local") {
            return local_forbidden(&path_for_auth);
        }
    }
    let path = request.uri().path().to_owned();
    let is_download = request.uri().query().is_some_and(|q| q.contains("download=true"));
    let is_get = request.method() == Method::GET || request.method() == Method::HEAD;
    let mut response = next.run(request).await;
    let immutable = is_get && !is_download && response.status().is_success() && is_immutable_path(&path);
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
        "default-src 'self'; img-src 'self' data:; media-src 'self' blob:; base-uri 'none'; object-src 'none'; frame-ancestors 'none'; form-action 'self'"
    ));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if immutable { "private, max-age=31536000, immutable" } else { "no-store" }),
    );
    response
}

fn is_immutable_path(path: &str) -> bool {
    if path.starts_with("/assets/") || path == "/favicon.svg" || path == "/licenses.txt" {
        return true;
    }
    if !path.starts_with("/api/projects/") {
        return false;
    }
    path.ends_with("/source")
        || path.ends_with("/poster")
        || path.ends_with("/video")
        || path.contains("/timeline/")
        || path.contains("/covers/")
        || (path.contains("/sounds/") && !path.ends_with("/sounds") && !path.ends_with("/collect") && !path.ends_with("/preview"))
}

#[derive(Serialize)]
struct Health {
    runtime: &'static str,
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pi_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_level: Option<String>,
    image_model: String,
    model_ready: bool,
    model_origin: String,
    engines: EngineStatus,
    max_captions: usize,
}

async fn status(State(app): State<Arc<App>>) -> Json<Health> {
    let provider = app.provider.read().await;
    if let ChatMode::Codex(choice) = &provider.chat {
        return Json(Health {
            runtime: "codex",
            model: choice.model.clone(),
            pi_provider: Some(agent::codex::ID.into()),
            thinking_level: choice.thinking_level.clone(),
            image_model: provider.image_model.clone(),
            model_ready: true,
            model_origin: "ChatGPT · 本机 Codex".into(),
            engines: app.health.clone(),
            max_captions: project::MAX_CAPTIONS,
        });
    }
    if let Some(pi) = &app.pi {
        let st = pi.status().await;
        return Json(Health {
            runtime: "pi",
            model: st.model,
            pi_provider: st.provider,
            thinking_level: st.thinking_level,
            image_model: provider.image_model.clone(),
            model_ready: st.ready && !matches!(provider.chat, ChatMode::Reselect),
            model_origin: st.origin,
            engines: app.health.clone(),
            max_captions: project::MAX_CAPTIONS,
        });
    }
    Json(Health {
        runtime: "responses",
        model: provider.model.clone(),
        pi_provider: None,
        thinking_level: None,
        model_ready: provider.ready() && !matches!(provider.chat, ChatMode::Reselect),
        image_model: provider.image_model.clone(),
        model_origin: provider.origin(),
        engines: app.health.clone(),
        max_captions: project::MAX_CAPTIONS,
    })
}

async fn models(State(app): State<Arc<App>>) -> Json<PiModelsSnapshot> {
    if let Some(pi) = &app.pi {
        return Json(pi.list_models().await);
    }
    let provider = app.provider.read().await;
    Json(PiModelsSnapshot {
        runtime: "responses",
        provider: None,
        model: provider.model.clone(),
        thinking_level: None,
        thinking_levels: Vec::new(),
        models: Vec::new(),
        accounts: crate::pi::auth::Options::new(false),
        openai_auth: None,
    })
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum ModelSettings {
    Codex { model: String, thinking_level: Option<String> },
    Set {
        model: String,
        #[serde(default)]
        key: String,
        image_model: Option<String>,
        provider: Option<String>,
        thinking_level: Option<String>,
    },
    Reset,
}

async fn configure(State(app): State<Arc<App>>, Json(settings): Json<ModelSettings>) -> ApiResult<Json<Health>> {
    // The server address is pinned at startup. Never return a credential or send
    // an existing credential to an address supplied by a web client.
    match settings {
        ModelSettings::Codex { model, thinking_level } => {
            let models = agent::codex::models().await.map_err(ApiError::bad)?;
            if !models.iter().any(|m| m.id == model && thinking_level.as_ref().is_none_or(|t| m.thinking_levels.contains(t))) {
                return Err(ApiError::bad("请选择本机 ChatGPT 可用的模型和思考强度"));
            }
            let mut p = app.provider.write().await;
            accounts::save(&app, agent::codex::ID, &model, thinking_level.as_deref(), None)?;
            p.chat = ChatMode::Codex(agent::codex::Selection { model, thinking_level });
        }
        ModelSettings::Set { model, key, image_model, provider, thinking_level } => {
            let mut p = app.provider.write().await;
            let mut next = p.clone();
            if let Some(pi) = &app.pi {
                if !key.trim().is_empty() || image_model.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                    let fallback_model = next.model.clone();
                    if !key.trim().is_empty() {
                        next.configure(&fallback_model, image_model.as_deref(), &key).map_err(ApiError::bad)?;
                    } else if let Some(img) = image_model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        if (1..=128).contains(&img.len()) && img.bytes().all(|c| c.is_ascii_graphic()) {
                            next.image_model = img.to_owned();
                        } else {
                            return Err(ApiError::bad("请填写有效的封面生图模型 ID"));
                        }
                    }
                }
                pi.configure_model(provider.as_deref(), &model, thinking_level.as_deref())
                    .await.map_err(ApiError::bad)?;
                let st = pi.status().await;
                accounts::save(&app, st.provider.as_deref().unwrap_or_default(), &st.model, st.thinking_level.as_deref(), st.openai_auth)?;
            } else {
                next.configure(&model, image_model.as_deref(), &key).map_err(ApiError::bad)?;
                accounts::clear(&app)?;
            }
            next.chat = ChatMode::Standard;
            *p = next;
        }
        ModelSettings::Reset => {
            let mut p = app.provider.write().await;
            accounts::clear(&app)?;
            if let Some(pi) = &app.pi {
                pi.reset_model().await;
            }
            *p = Provider::from_env().map_err(ApiError::internal)?;
        }
    }
    Ok(status(State(app)).await)
}

async fn projects(State(app): State<Arc<App>>) -> Json<Vec<ProjectEntry>> {
    Json(app.store.list().await)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Name {
    #[serde(default)]
    name: String,
}

impl Name {
    fn checked(&self) -> ApiResult<&str> {
        let name = self.name.trim();
        if name.chars().count() > 64 || name.chars().any(char::is_control) {
            return Err(ApiError::bad("项目名须在 64 字以内"));
        }
        Ok(name)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateProject {
    #[serde(default)]
    name: String,
    workspace_dir: Option<String>,
}

fn workspace_lease_api_error(error: OwnerError) -> ApiError {
    match error {
        OwnerError::WorkspaceBusy { .. } => ApiError::with_code(
            StatusCode::CONFLICT,
            "workspace_busy",
            "工作区已被另一个 Cutline 所有者占用",
        ),
        OwnerError::WorkspaceStale { .. } => ApiError::with_code(
            StatusCode::CONFLICT,
            "workspace_stale",
            "工作区路径已被替换或旧租约已失效",
        ),
        OwnerError::WorkspaceLease { .. } => ApiError::with_code(
            StatusCode::CONFLICT,
            "workspace_lease_error",
            "无法取得工作区独占租约",
        ),
        other => ApiError::conflict(format!("{}: {}", other.code(), other)),
    }
}

fn workspace_marker_api_error(error: String) -> ApiError {
    eprintln!("Cutline: 工作区同步完成标记异常：{error}");
    ApiError::with_code(
        StatusCode::INTERNAL_SERVER_ERROR,
        "workspace_marker_error",
        format!("工作区同步完成标记异常：{error}"),
    )
}

fn workspace_probe_api_error(error: crate::application::ApplicationError) -> ApiError {
    match error.code {
        "workspace_busy" => ApiError::with_code(
            StatusCode::CONFLICT,
            "workspace_busy",
            "工作区已被另一个 Cutline 所有者占用",
        ),
        "workspace_stale" => ApiError::with_code(
            StatusCode::CONFLICT,
            "workspace_stale",
            "工作区路径已被替换或旧租约已失效",
        ),
        "workspace_lease_error" => ApiError::with_code(
            StatusCode::CONFLICT,
            "workspace_lease_error",
            "无法取得工作区独占租约",
        ),
        _ => ApiError::conflict(error.message),
    }
}

async fn create(State(app): State<Arc<App>>, Json(body): Json<CreateProject>) -> ApiResult<(StatusCode, Json<Project>)> {
    let checked_name = Name { name: body.name }.checked()?.to_owned();
    if let Some(raw_ws) = body
        .workspace_dir
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
    {
        let owners = workspace_owners_for_api(app.store.data_dir());
        let permit = owners.transaction_permit();
        return match tokio::spawn(async move {
            let _permit = permit;
            create_with_workspace(app, checked_name, raw_ws).await
        })
        .await
        {
            Ok(result) => result,
            Err(error) => Err(ApiError::internal(error)),
        };
    }
    let owners = workspace_owners_for_api(app.store.data_dir());
    if owners.shutdown_handle().is_cancelled() {
        return Err(ApiError::unavailable("Cutline 服务正在关闭"));
    }
    let project = app.store.create(checked_name).await.map_err(ApiError::internal)?;
    Ok((StatusCode::CREATED, Json(project)))
}

async fn create_with_workspace(
    app: Arc<App>,
    checked_name: String,
    raw_ws: String,
) -> ApiResult<(StatusCode, Json<Project>)> {
    let expanded = workspace_sync::expand_user_path(&raw_ws);
    let owners = workspace_owners_for_api(app.store.data_dir());
    let valid = match workspace_sync::validate_workspace_dir(&expanded, app.store.data_dir()) {
        Ok(valid) => valid,
        Err(error) => {
            owners.remove_if_stale(&expanded);
            return Err(ApiError::bad(error));
        }
    };
    // Serialize create/bind/sync transactions for this canonical workspace so
    // concurrent POST /api/projects requests reuse one bound project.
    let _operation_lock = owners.lock_workspace_operation(&valid).await;
    if owners.shutdown_handle().is_cancelled() {
        return Err(ApiError::unavailable("Cutline 服务正在关闭"));
    }
    let (newly_acquired, token) = owners
        .acquire_if_absent_pinned(&valid)
        .map_err(workspace_lease_api_error)?;
    let mut lease_guard = WorkspaceLeaseGuard::new(owners.clone(), token);
    if let Some(existing) = app.store.find_by_workspace_dir(&valid).await {
        let before_snapshot = existing.snapshot().await;
        let rollback = crate::application::locate::WorkspaceRollback::capture(&before_snapshot);
        match existing.acquire() {
            Ok(guard) => {
                lease_guard.attach_writer_guard(guard);
                lease_guard.attach_cleanup(existing.clone(), rollback);
            }
            Err(error) => {
                if newly_acquired {
                    if let Err(commit_error) = lease_guard.commit() {
                        lease_guard.release_failed();
                        return Err(workspace_lease_api_error(commit_error));
                    }
                } else {
                    lease_guard.release_failed();
                }
                return Err(ApiError::conflict(error.to_string()));
            }
        }
        let shutdown = owners.shutdown_handle();
        let sync_result = tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                lease_guard.rollback_and_release().await;
                return Err(ApiError::unavailable("Cutline 服务正在关闭"));
            }
            result = workspace_sync::sync_workspace_locked(
                &app.engines,
                &existing,
                app.store.data_dir(),
                None,
            ) => result,
        };
        match sync_result
        {
            Ok(_) => {
                if let Err(marker_error) =
                    crate::application::locate::mark_workspace_sync_committed(&existing)
                {
                    lease_guard.rollback_and_release().await;
                    return Err(workspace_marker_api_error(marker_error));
                }
                match lease_guard.commit() {
                    Ok(()) => return Ok((StatusCode::OK, Json(existing.snapshot().await))),
                    Err(commit_error) => {
                        lease_guard.rollback_and_release().await;
                        return Err(workspace_lease_api_error(commit_error));
                    }
                }
            }
            Err(error) => {
                let _ = lease_guard.restore_cleanup().await;
                match lease_guard.commit() {
                    Ok(()) => return Err(ApiError::bad(error)),
                    Err(commit_error) => {
                        lease_guard.release_failed();
                        return Err(workspace_lease_api_error(commit_error));
                    }
                }
            }
        }
    }
    if !newly_acquired
        && let Err(error) = lease_guard.promote_to_ref()
    {
        lease_guard.release_failed();
        return Err(workspace_lease_api_error(error));
    }
    if owners.shutdown_handle().is_cancelled() {
        lease_guard.release_failed();
        return Err(ApiError::unavailable("Cutline 服务正在关闭"));
    }
    let created = app.store.create(checked_name).await.map_err(|error| {
        lease_guard.release_failed();
        ApiError::internal(error)
    })?;
    let ws = match workspace(&app, created.id).await {
        Ok(ws) => ws,
        Err(error) => {
            lease_guard.release_failed();
            return Err(error);
        }
    };
    let before_snapshot = ws.snapshot().await;
    let rollback = crate::application::locate::WorkspaceRollback::capture(&before_snapshot);
    match ws.acquire() {
        Ok(guard) => {
            lease_guard.attach_writer_guard(guard);
            lease_guard.replace_cleanup(ws.clone(), rollback);
        }
        Err(error) => {
            lease_guard.release_failed();
            return Err(ApiError::conflict(error.to_string()));
        }
    }
    let shutdown = owners.shutdown_handle();
    let sync_result = tokio::select! {
        biased;
        _ = shutdown.cancelled() => {
            lease_guard.rollback_and_release().await;
            return Err(ApiError::unavailable("Cutline 服务正在关闭"));
        }
        result = workspace_sync::sync_workspace_locked(
            &app.engines,
            &ws,
            app.store.data_dir(),
            Some(valid.clone()),
        ) => result,
    };
    match sync_result
    {
        Ok(_) => {
            if let Err(marker_error) =
                crate::application::locate::mark_workspace_sync_committed(&ws)
            {
                lease_guard.rollback_and_release().await;
                return Err(workspace_marker_api_error(marker_error));
            }
            match lease_guard.commit() {
                Ok(()) => Ok((StatusCode::CREATED, Json(ws.snapshot().await))),
                Err(commit_error) => {
                    lease_guard.rollback_and_release().await;
                    Err(workspace_lease_api_error(commit_error))
                }
            }
        }
        Err(error) => {
            let currently_bound = ws
                .read(|project| project.workspace_dir.as_deref() == Some(valid.as_path()))
                .await;
            if !currently_bound {
                lease_guard.release_failed();
                return Err(ApiError::bad(error));
            }
            let restored = lease_guard.restore_cleanup().await;
            if restored {
                lease_guard.release_failed();
                return Err(ApiError::bad(error));
            }
            match lease_guard.commit() {
                Ok(()) => Err(ApiError::bad(error)),
                Err(commit_error) => {
                    lease_guard.release_failed();
                    Err(workspace_lease_api_error(commit_error))
                }
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FsListRequest {
    path: Option<String>,
}

async fn list_fs(State(app): State<Arc<App>>, Json(body): Json<FsListRequest>) -> ApiResult<Json<workspace_sync::DirListing>> {
    let data_dir = app.store.data_dir().to_path_buf();
    let raw = body.path;
    let listing = tokio::time::timeout(
        Duration::from_secs(4),
        tokio::task::spawn_blocking(move || workspace_sync::list_directory(raw.as_deref(), &data_dir)),
    )
    .await
    .map_err(|_| ApiError::bad("读取该目录超时（若系统弹出了文件夹访问权限提示，请允许后重试）"))?
    .map_err(ApiError::internal)?
    .map_err(ApiError::bad)?;
    Ok(Json(listing))
}

#[derive(Serialize)]
struct PickedFolder {
    path: Option<String>,
}

async fn pick_fs() -> ApiResult<Json<PickedFolder>> {
    let chosen = workspace_sync::pick_system_folder().await.map_err(ApiError::bad)?;
    Ok(Json(PickedFolder {
        path: chosen.map(|p| p.to_string_lossy().into_owned()),
    }))
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum WorkspaceAction {
    Bind { path: String },
    Sync,
    Clear,
}

#[derive(Serialize)]
struct WorkspaceResponse {
    project: Project,
    summary: Option<workspace_sync::SyncSummary>,
}

async fn manage_workspace(
    State(app): State<Arc<App>>,
    Path(id): Path<Uuid>,
    Json(action): Json<WorkspaceAction>,
) -> ApiResult<Json<WorkspaceResponse>> {
    let owners = workspace_owners_for_api(app.store.data_dir());
    let permit = owners.transaction_permit();
    match tokio::spawn(async move {
        let _permit = permit;
        manage_workspace_inner(app, id, action).await
    })
    .await
    {
        Ok(result) => result,
        Err(error) => Err(ApiError::internal(error)),
    }
}

async fn manage_workspace_inner(
    app: Arc<App>,
    id: Uuid,
    action: WorkspaceAction,
) -> ApiResult<Json<WorkspaceResponse>> {
    let ws = workspace(&app, id).await?;
    let owners = workspace_owners_for_api(app.store.data_dir());
    if owners.shutdown_handle().is_cancelled() {
        return Err(ApiError::unavailable("Cutline 服务正在关闭"));
    }
    let mut write_guard = Some(ws.acquire().map_err(ApiError::conflict)?);
    match action {
        WorkspaceAction::Bind { path } => {
            let trimmed = path.trim();
            if trimmed.is_empty() {
                return Err(ApiError::bad("请选择或输入工作区目录路径"));
            }
            let expanded = workspace_sync::expand_user_path(trimmed);
            let valid = match workspace_sync::validate_workspace_dir(&expanded, app.store.data_dir()) {
                Ok(valid) => valid,
                Err(error) => {
                    owners.remove_if_stale(&expanded);
                    return Err(ApiError::bad(error));
                }
            };
            let _operation_lock = owners.lock_workspace_operation(&valid).await;
            if owners.shutdown_handle().is_cancelled() {
                return Err(ApiError::unavailable("Cutline 服务正在关闭"));
            }
            let before_snapshot = ws.snapshot().await;
            let old_workspace = before_snapshot.workspace_dir.clone();
            let rollback = crate::application::locate::WorkspaceRollback::capture(&before_snapshot);
            let same = old_workspace
                .as_deref()
                .is_some_and(|old| old == valid.as_path());
            let token = if same {
                owners
                    .acquire_if_absent_pinned(&valid)
                    .map_err(workspace_lease_api_error)?
                    .1
            } else {
                owners
                    .retain_pinned(&valid)
                    .map_err(workspace_lease_api_error)?
            };
            let mut lease_guard = WorkspaceLeaseGuard::new(owners.clone(), token);
            if let Some(guard) = write_guard.take() {
                lease_guard.attach_writer_guard(guard);
            }
            lease_guard.attach_cleanup(ws.clone(), rollback);
            let shutdown = owners.shutdown_handle();
            let sync_result = tokio::select! {
                biased;
                _ = shutdown.cancelled() => {
                    lease_guard.rollback_and_release().await;
                    return Err(ApiError::unavailable("Cutline 服务正在关闭"));
                }
                result = workspace_sync::sync_workspace_locked(
                    &app.engines,
                    &ws,
                    app.store.data_dir(),
                    Some(valid.clone()),
                ) => result,
            };
            match sync_result {
                Ok(summary) => {
                    if let Err(marker_error) =
                        crate::application::locate::mark_workspace_sync_committed(&ws)
                    {
                        lease_guard.rollback_and_release().await;
                        return Err(workspace_marker_api_error(marker_error));
                    }
                    match lease_guard.commit() {
                        Ok(()) => {
                            if !same
                                && let Some(old) = old_workspace
                                && old != valid
                            {
                                owners.release(&old);
                            }
                            Ok(Json(WorkspaceResponse {
                                project: ws.snapshot().await,
                                summary: Some(summary),
                            }))
                        }
                        Err(commit_error) => {
                            lease_guard.rollback_and_release().await;
                            Err(workspace_lease_api_error(commit_error))
                        }
                    }
                }
                Err(error) => {
                    let currently_bound = ws
                        .read(|project| project.workspace_dir.as_deref() == Some(valid.as_path()))
                        .await;
                    if same {
                        let _ = lease_guard.restore_cleanup().await;
                        match lease_guard.commit() {
                            Ok(()) => return Err(ApiError::bad(error)),
                            Err(commit_error) => {
                                lease_guard.release_failed();
                                return Err(workspace_lease_api_error(commit_error));
                            }
                        }
                    }
                    if currently_bound {
                        let restored = lease_guard.restore_cleanup().await;
                        if restored {
                            lease_guard.release_failed();
                            return Err(ApiError::bad(error));
                        }
                        match lease_guard.commit() {
                            Ok(()) => {
                                if let Some(old) = old_workspace
                                    && old != valid
                                {
                                    owners.release(&old);
                                }
                                return Err(ApiError::bad(error));
                            }
                            Err(commit_error) => {
                                lease_guard.release_failed();
                                return Err(workspace_lease_api_error(commit_error));
                            }
                        }
                    }
                    lease_guard.release_failed();
                    Err(ApiError::bad(error))
                }
            }
        }
        WorkspaceAction::Sync => {
            let current = ws.read(|project| project.workspace_dir.clone()).await;
            let mut _operation_lock = None;
            let mut sync_guard: Option<(bool, WorkspaceLeaseGuard)> = None;
            if let Some(current_path) = &current {
                if let Err(error) =
                    workspace_sync::validate_workspace_dir(current_path, app.store.data_dir())
                {
                    owners.remove_if_stale(current_path);
                    return Err(ApiError::bad(error));
                }
                _operation_lock = Some(owners.lock_workspace_operation(current_path).await);
                if owners.shutdown_handle().is_cancelled() {
                    return Err(ApiError::unavailable("Cutline 服务正在关闭"));
                }
                let (newly, token) = owners
                    .acquire_if_absent_pinned(current_path)
                    .map_err(workspace_lease_api_error)?;
                let before_snapshot = ws.snapshot().await;
                let rollback = crate::application::locate::WorkspaceRollback::capture(&before_snapshot);
                let mut lease_guard = WorkspaceLeaseGuard::new(owners.clone(), token);
                if let Some(guard) = write_guard.take() {
                    lease_guard.attach_writer_guard(guard);
                }
                lease_guard.attach_cleanup(ws.clone(), rollback);
                sync_guard = Some((newly, lease_guard));
            }
            let shutdown = owners.shutdown_handle();
            let sync_result = tokio::select! {
                biased;
                _ = shutdown.cancelled() => {
                    if let Some((_, lease_guard)) = &mut sync_guard {
                        lease_guard.rollback_and_release().await;
                    }
                    return Err(ApiError::unavailable("Cutline 服务正在关闭"));
                }
                result = workspace_sync::sync_workspace_locked(
                    &app.engines,
                    &ws,
                    app.store.data_dir(),
                    None,
                ) => result,
            };
            match sync_result {
                Ok(summary) => {
                    if let Some((_, lease_guard)) = &mut sync_guard {
                        if current.is_some()
                            && let Err(marker_error) =
                                crate::application::locate::mark_workspace_sync_committed(&ws)
                        {
                            lease_guard.rollback_and_release().await;
                            return Err(workspace_marker_api_error(marker_error));
                        }
                        if let Err(commit_error) = lease_guard.commit() {
                            lease_guard.rollback_and_release().await;
                            return Err(workspace_lease_api_error(commit_error));
                        }
                    }
                    Ok(Json(WorkspaceResponse {
                        project: ws.snapshot().await,
                        summary: Some(summary),
                    }))
                }
                Err(error) => {
                    if let Some((newly_acquired, lease_guard)) = &mut sync_guard {
                        if *newly_acquired {
                            let _ = lease_guard.restore_cleanup().await;
                            if let Err(commit_error) = lease_guard.commit() {
                                lease_guard.release_failed();
                                return Err(workspace_lease_api_error(commit_error));
                            }
                        } else {
                            lease_guard.release_failed();
                        }
                    }
                    Err(ApiError::bad(error))
                }
            }
        }
        WorkspaceAction::Clear => {
            let old_workspace = ws.read(|project| project.workspace_dir.clone()).await;
            let _operation_lock = if let Some(old) = &old_workspace {
                Some(owners.lock_workspace_operation(old).await)
            } else {
                None
            };
            if owners.shutdown_handle().is_cancelled() {
                return Err(ApiError::unavailable("Cutline 服务正在关闭"));
            }
            if let Some(old) = &old_workspace
                && !owners.is_held(old)
            {
                crate::application::locate::ensure_workspace_available(&old)
                    .map_err(workspace_probe_api_error)?;
            }
            let project = workspace_sync::clear_workspace_locked(&ws)
                .await
                .map_err(ApiError::internal)?;
            crate::application::locate::clear_workspace_sync_committed(&ws);
            if let Some(old) = old_workspace {
                owners.release(&old);
            }
            Ok(Json(WorkspaceResponse { project, summary: None }))
        }
    }
}

async fn rename(State(app): State<Arc<App>>, Path(id): Path<Uuid>, Json(body): Json<Name>) -> ApiResult<Json<Project>> {
    let name = body.checked()?;
    if name.is_empty() {
        return Err(ApiError::bad("请填写项目名"));
    }
    let workspace = workspace(&app, id).await?;
    let _write = workspace.acquire().map_err(ApiError::conflict)?;
    Ok(Json(workspace.update(|project| {
        project.name = name.into();
        Ok(project.clone())
    }).await.map_err(ApiError::internal)?))
}

async fn project(State(app): State<Arc<App>>, Path(id): Path<Uuid>) -> ApiResult<Json<Project>> {
    Ok(Json(workspace(&app, id).await?.live_snapshot().await))
}

#[derive(Deserialize)]
struct EventQuery {
    #[serde(default)]
    delta: bool,
}

async fn project_events(State(app): State<Arc<App>>, Path(id): Path<Uuid>, Query(q): Query<EventQuery>) -> ApiResult<Response> {
    let workspace = workspace(&app, id).await?;
    let mut rx = workspace.subscribe();
    let (mut writer, reader) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let Ok((mut generation, initial)) = workspace.stream_event(None).await else { return };
        if writer.write_all(initial.as_bytes()).await.is_err() { return; }
        let mut last_sent = tokio::time::Instant::now();
        loop {
            tokio::select! {
                changed = rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let elapsed = last_sent.elapsed();
                    if elapsed < Duration::from_millis(35) {
                        tokio::time::sleep(Duration::from_millis(35) - elapsed).await;
                    }
                    let _ = rx.borrow_and_update();
                    let Ok((next, payload)) = workspace.stream_event(q.delta.then_some(generation)).await else { break };
                    generation = next;
                    if writer.write_all(payload.as_bytes()).await.is_err() { break; }
                    last_sent = tokio::time::Instant::now();
                }
                _ = tokio::time::sleep(Duration::from_secs(15)) => {
                    if writer.write_all(b": keep-alive\n\n").await.is_err() {
                        break;
                    }
                }
            }
        }
    });
    let body = Body::from_stream(ReaderStream::new(reader));
    Ok((
        [
            (header::CONTENT_TYPE, "text/event-stream; charset=utf-8"),
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        body,
    ).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InternalToolRequest {
    tool: String,
    #[serde(default)]
    arguments: Value,
}

async fn internal_tool(
    State(app): State<Arc<App>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<InternalToolRequest>,
) -> ApiResult<Json<Value>> {
    let workspace = workspace(&app, id).await?;
    let token = headers
        .get("x-cutline-internal-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let Some((turn_id, cancel)) = workspace.active_turn_for_token(token).await else {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "内部工具令牌无效或当前没有运行中的对话"));
    };
    let provider = app.provider.read().await.clone();
    let requires_commit = agent::tool_requires_commit(&body.tool, &body.arguments);
    // Keep an Arc clone of the active turn's writer proof alive for the whole
    // internal tool call. The guard is never removed or reacquired; T07 only
    // reuses it inside a task-local scope matching this exact Workspace.
    let holding = turn_writer_holding(turn_id);
    let future = agent::use_pi_tool(
        &body.tool,
        body.arguments,
        &provider,
        &app.engines,
        &workspace,
        turn_id,
        cancel.clone(),
    );
    let outcome = if requires_commit {
        match holding.as_ref() {
            Some(holding) => {
                crate::store::scope_with_turn_writer(holding.guard(), future).await
            }
            None => future.await,
        }
    } else {
        future.await
    };
    drop(holding);
    match outcome {
        Ok(outcome) => {
            let (summary, content) = outcome.into_pi();
            Ok(Json(json!({
                "ok": true,
                "summary": summary,
                "content": content,
            })))
        }
        Err(error) => {
            if let Some(failure) = error.downcast_ref::<agent::ToolFailure>() {
                let mut payload = json!({
                    "ok": false,
                    "error": failure.message,
                    "code": failure.code,
                    "retryable": failure.retryable,
                    "details": failure.details,
                });
                if let Some(commit) = &failure.commit {
                    payload["commit"] = commit.clone();
                }
                Ok(Json(payload))
            } else {
                Ok(Json(json!({
                    "ok": false,
                    "error": error.to_string(),
                })))
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DropRequest {
    token: Uuid,
}

#[derive(Serialize)]
struct DropResult {
    project: Project,
    errors: Vec<String>,
}

async fn import_drop(
    State(app): State<Arc<App>>, Path(id): Path<Uuid>, Json(request): Json<DropRequest>,
) -> ApiResult<Json<DropResult>> {
    let workspace = workspace(&app, id).await?;
    let paths = app.store.take_desktop_drop(request.token)
        .ok_or_else(|| ApiError::conflict("拖放已失效，请重新拖入素材"))?;
    let _write = workspace.acquire().map_err(ApiError::conflict)?;
    let mut errors = Vec::new();
    for path in paths {
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if let Err(error) = agent::import_dropped_file(&app.engines, &workspace, path).await {
            errors.push(format!("{name}: {error}"));
        }
    }
    Ok(Json(DropResult { project: workspace.snapshot().await, errors }))
}

async fn import(State(app): State<Arc<App>>, Path(id): Path<Uuid>, mut multipart: Multipart) -> ApiResult<Json<Project>> {
    let workspace = workspace(&app, id).await?;
    let _write = workspace.acquire().map_err(ApiError::conflict)?;
    let project = workspace.snapshot().await;
    if project.assets.len() >= MAX_ASSETS {
        return Err(ApiError::bad(format!("每个项目最多导入 {MAX_ASSETS} 个素材")));
    }
    if !app.health.ffprobe || !app.health.ffmpeg {
        return Err(ApiError::unavailable("导入素材需要 FFmpeg 和 FFprobe"));
    }
    let mut field = multipart.next_field().await.map_err(ApiError::multipart)?
        .filter(|field| field.name() == Some("file")).ok_or_else(|| ApiError::bad("请选择视频文件"))?;
    let filename = field.file_name().unwrap_or_default().rsplit(['/', '\\']).next().unwrap_or_default();
    let extension = filename.rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase()).unwrap_or_default();
    if !matches!(extension.as_str(), "mp4" | "mov" | "mkv" | "webm") {
        return Err(ApiError::bad("请选择 MP4、MOV、MKV 或 WebM 视频"));
    }
    let name: String = filename.chars().filter(|ch| !ch.is_control()).take(120).collect();
    let media_dir = workspace.dir.join("media");
    let incoming = tempfile::Builder::new().prefix(".incoming-").tempfile_in(&media_dir).map_err(ApiError::internal)?;
    let mut file = tokio::fs::File::from_std(incoming.reopen().map_err(ApiError::internal)?);
    let mut received = 0;
    while let Some(bytes) = field.chunk().await.map_err(ApiError::multipart)? {
        received += bytes.len();
        if received > MAX_UPLOAD {
            return Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "单个素材不能超过 2 GiB"));
        }
        file.write_all(&bytes).await.map_err(ApiError::internal)?;
    }
    drop(field);
    if received == 0 || multipart.next_field().await.map_err(ApiError::multipart)?.is_some() {
        return Err(ApiError::bad("请一次提交一个非空视频"));
    }
    file.sync_all().await.map_err(ApiError::internal)?;
    drop(file);

    let (project, _) = agent::import_video_staged(&app.engines, &workspace, incoming, name, extension)
        .await
        .map_err(ApiError::bad)?;
    Ok(Json(project))
}

async fn search_sounds(Json(body): Json<catalog::Search>) -> ApiResult<Json<Vec<catalog::Hit>>> {
    Ok(Json(catalog::search(body).await.map_err(ApiError::bad)?))
}

async fn import_sound(State(app): State<Arc<App>>, Path(id): Path<Uuid>, mut body: Multipart) -> ApiResult<Json<Project>> {
    let workspace = workspace(&app, id).await?;
    let _write = workspace.acquire().map_err(ApiError::conflict)?;
    let file = body.next_field().await.map_err(|_| ApiError::bad("音频上传失败"))?
        .filter(|f| f.name() == Some("file")).ok_or_else(|| ApiError::bad("请选择声音文件"))?;
    let name = file.file_name().unwrap_or("本地音频").rsplit(['/', '\\']).next().unwrap_or_default()
        .chars().filter(|c| !c.is_control()).take(120).collect();
    let bytes = file.bytes().await.map_err(|_| ApiError::bad("音频上传不完整或超过 64 MiB"))?.to_vec();
    let input = audio::Input { name, bytes, credit: None, synth: None, workspace_rel: None };
    audio::import(&app.engines, &workspace, input, None).await.map_err(ApiError::bad)?;
    Ok(Json(workspace.snapshot().await))
}

async fn collect_sound(
    State(app): State<Arc<App>>, Path(id): Path<Uuid>, Json(body): Json<catalog::Collect>,
) -> ApiResult<Json<Project>> {
    let workspace = workspace(&app, id).await?;
    let _write = workspace.acquire().map_err(ApiError::conflict)?;
    catalog::collect(&app.engines, &workspace, body.id, None).await.map_err(ApiError::bad)?;
    Ok(Json(workspace.snapshot().await))
}

async fn sound_file(State(app): State<Arc<App>>, Path((id, key)): Path<(Uuid, Uuid)>, request: Request) -> ApiResult<Response> {
    let workspace = workspace(&app, id).await?;
    workspace.read(|p| p.sound(key).map(|_| ())).await.map_err(ApiError::missing)?;
    serve_file(workspace.sound_path(key), request).await
}

async fn preview_sound(
    State(app): State<Arc<App>>, Path(id): Path<Uuid>, Json(body): Json<catalog::Collect>,
) -> ApiResult<Response> {
    let workspace = workspace(&app, id).await?;
    let (file, _) = catalog::candidate(&app.engines, &workspace, body.id, true).await.map_err(ApiError::bad)?;
    let bytes = tokio::fs::read(file).await.map_err(ApiError::internal)?;
    Ok(([(header::CONTENT_TYPE, "audio/flac")], bytes).into_response())
}

async fn audition(
    State(app): State<Arc<App>>, Path((id, version)): Path<(Uuid, Uuid)>, Json(mix): Json<Mix>,
) -> ApiResult<Response> {
    let workspace = workspace(&app, id).await?;
    let project = workspace.snapshot().await;
    let version = project.revision(version).map_err(ApiError::missing)?;
    let file = audio::trial_audio(&app.engines, &workspace, &project, version, &mix).await.map_err(ApiError::bad)?;
    let bytes = tokio::fs::read(file).await.map_err(ApiError::internal)?;
    Ok(([(header::CONTENT_TYPE, "audio/mp4")], bytes).into_response())
}

async fn credits(State(app): State<Arc<App>>, Path((id, version)): Path<(Uuid, Uuid)>) -> ApiResult<Response> {
    let project = workspace(&app, id).await?.snapshot().await;
    let version = project.revision(version).map_err(ApiError::missing)?;
    let content = audio::credits(&project, &version.mix);
    let name = format!("attachment; filename=\"cutline-v{}-credits.txt\"", version.number);
    Ok(([(header::CONTENT_DISPOSITION, name)], content).into_response())
}

async fn upload_image(State(app): State<Arc<App>>, Path(id): Path<Uuid>, mut body: Multipart) -> ApiResult<Json<Project>> {
    let workspace = workspace(&app, id).await?;
    let _write = workspace.acquire().map_err(ApiError::conflict)?;
    cover::check_capacity(&workspace.snapshot().await).map_err(ApiError::bad)?;
    let image = body.next_field().await.map_err(|_| ApiError::bad("图片上传失败"))?
        .filter(|f| f.name() == Some("file")).ok_or_else(|| ApiError::bad("请选择封面底图"))?;
    let name = image.file_name().unwrap_or("本地图片").rsplit(['/', '\\']).next().unwrap_or_default()
        .chars().filter(|c| !c.is_control()).take(80).collect();
    let data = image.bytes().await.map_err(|_| ApiError::bad("图片上传不完整或超过 16 MiB"))?;
    cover::add_artwork(&workspace, data.to_vec(), name, None).await.map_err(ApiError::bad)?;
    Ok(Json(workspace.snapshot().await))
}

async fn generate_image(
    State(app): State<Arc<App>>, Path(id): Path<Uuid>, Json(body): Json<Generation>,
) -> ApiResult<Json<Project>> {
    let workspace = workspace(&app, id).await?;
    let _write = workspace.acquire().map_err(ApiError::conflict)?;
    let provider = app.provider.read().await.clone();
    provider.generate_background(&workspace, body).await.map_err(ApiError::bad)?;
    Ok(Json(workspace.snapshot().await))
}

async fn cover_preview(
    State(app): State<Arc<App>>, Path(id): Path<Uuid>, Json(body): Json<Design>,
) -> ApiResult<Json<String>> {
    let workspace = workspace(&app, id).await?;
    let jpg = cover::render(&app.engines, &workspace, &workspace.snapshot().await, &body, true).await.map_err(ApiError::bad)?;
    Ok(Json(STANDARD.encode(jpg)))
}

async fn save_cover(
    State(app): State<Arc<App>>, Path(id): Path<Uuid>, Json(body): Json<Design>,
) -> ApiResult<Json<Project>> {
    let workspace = workspace(&app, id).await?;
    let _write = workspace.acquire().map_err(ApiError::conflict)?;
    cover::save(&app.engines, &workspace, &workspace.snapshot().await, body, None).await.map_err(ApiError::bad)?;
    Ok(Json(workspace.snapshot().await))
}

async fn cover_file(
    State(app): State<Arc<App>>, Path((id, key)): Path<(Uuid, Uuid)>,
    Query(query): Query<DownloadQuery>, request: Request,
) -> ApiResult<Response> {
    let workspace = workspace(&app, id).await?;
    let project = workspace.snapshot().await;
    let cover = project.covers.iter().find(|item| item.id == key).ok_or_else(|| ApiError::missing("没有这张封面"))?;
    let path = workspace.dir.join("covers").join(format!("{key}.jpg"));
    let mut response = serve_file(path, request).await?;
    if query.download && response.status().is_success() {
        let name = format!("attachment; filename=\"cutline-cover-{}.jpg\"", cover.number);
        response.headers_mut().insert(header::CONTENT_DISPOSITION, HeaderValue::from_str(&name).unwrap());
    }
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Prompt {
    text: String,
    selection: Option<Selection>,
    #[serde(default)]
    additional_selections: Vec<Selection>,
    cover: Option<Design>,
    mix_draft: Option<project::MixDraft>,
}

async fn prompt(State(app): State<Arc<App>>, Path(id): Path<Uuid>, Json(body): Json<Prompt>) -> ApiResult<(StatusCode, Json<Project>)> {
    let workspace = workspace(&app, id).await?;
    let write = match workspace.acquire_turn_writer() {
        Ok(guard) => guard,
        Err(_) => {
            let snapshot = workspace.snapshot().await;
            let terminal_turn_id = snapshot
                .turns
                .last()
                .filter(|turn| turn.status != project::Status::Running)
                .map(|turn| turn.id);
            let own_holding = terminal_turn_id.and_then(turn_writer_holding);
            if let Some(holding) = own_holding {
                // Only the previous terminal turn's own writer slot is waited
                // on (event-driven, bounded). Running turns (e.g. slow preview),
                // other projects' turns, and non-turn writers (upload/manual
                // edit) return 409 immediately.
                wait_for_own_turn_writer_release(holding).await;
                workspace
                    .acquire_turn_writer()
                    .map_err(ApiError::conflict)?
            } else if terminal_turn_id.is_some() {
                // Close the cleanup-vs-lookup race: the previous terminal
                // turn may have dropped its guard and weak slot between our
                // first acquire failure and the snapshot/lookup. One immediate
                // retry succeeds if it freed; a non-turn writer still fails
                // fast with 409 and is never waited on.
                workspace
                    .acquire_turn_writer()
                    .map_err(ApiError::conflict)?
            } else {
                return Err(ApiError::conflict("当前项目正在处理素材或执行剪辑"));
            }
        }
    };
    let text = body.text.trim();
    if text.is_empty() || text.chars().count() > 4000 {
        return Err(ApiError::bad("请输入 1–4000 字的剪辑要求"));
    }
    if workspace.read(|p| p.workspace_dir.is_some()).await
        && let Err(err) = workspace_sync::sync_workspace_locked(&app.engines, &workspace, app.store.data_dir(), None).await
    {
        workspace.update(|p| {
            p.workspace_issues = vec![err.to_string()];
            Ok(())
        }).await.map_err(ApiError::internal)?;
    }
    let provider = app.provider.read().await.clone();
    let model_name = if matches!(provider.chat, ChatMode::Reselect) {
        return Err(ApiError::unavailable("原模型或登录方式已变化，请重新选择模型"));
    } else if let ChatMode::Codex(choice) = &provider.chat {
        choice.model.clone()
    } else if let Some(pi) = &app.pi {
        let st = pi.status().await;
        if !st.ready {
            return Err(ApiError::unavailable("请先在模型设置里登录并选择可用模型"));
        }
        st.model
    } else {
        if !provider.ready() {
            return Err(ApiError::unavailable("请先在模型设置里填写 API 密钥"));
        }
        provider.model.clone()
    };
    let project = workspace.snapshot().await;
    project
        .validate_selections(body.selection, &body.additional_selections)
        .map_err(ApiError::bad)?;
    if let Some(cover) = &body.cover {
        cover.validate().map_err(ApiError::bad)?;
    }
    if let Some(draft) = &body.mix_draft {
        let video = project.current().filter(|v| v.id == draft.revision_id)
            .ok_or_else(|| ApiError::conflict("混音草稿所用的成片已变化"))?;
        draft.mix.validate(&project, video.rate, video.frames).map_err(ApiError::bad)?;
    }
    let mut turn = Turn::new(text.into(), body.selection, Some(model_name));
    turn.additional_selections = body.additional_selections;
    turn.cover = body.cover;
    turn.mix_draft = body.mix_draft;
    let cancel = CancellationToken::new();
    if workspace
        .snapshot()
        .await
        .turns
        .last()
        .is_some_and(|turn| turn.status == project::Status::Running)
    {
        return Err(ApiError::conflict("当前项目正在处理素材或执行剪辑"));
    }
    let project = workspace.begin(turn.clone(), cancel.clone()).await.map_err(ApiError::internal)?;
    if matches!(provider.chat, ChatMode::Standard) && let Some(pi) = app.pi.clone() {
        let cleanup = install_turn_writer(turn.id, write);
        tokio::spawn(async move {
            let _cleanup = cleanup;
            pi.run_turn_managed(workspace, turn, cancel).await;
        });
    } else {
        let cleanup = install_turn_writer(turn.id, write);
        tokio::spawn(async move {
            let _cleanup = cleanup;
            let task = agent::run_turn(&provider, &app.engines, &workspace, &turn);
            agent::run(&workspace, turn.id, cancel, task).await;
        });
    }
    Ok((StatusCode::ACCEPTED, Json(project)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManualEdit {
    expected_revision: Option<Uuid>,
    action: Action,
    selection: Option<Selection>,
    #[serde(default)]
    ranges: Vec<FrameSpan>,
    mix: Option<MixInput>,
    frame: Option<i64>,
    clip_id: Option<Uuid>,
    after_clip_id: Option<Uuid>,
    scale: Option<f32>,
    focus_x: Option<u8>,
    focus_y: Option<u8>,
    speed: Option<f32>,
    gain_db: Option<f32>,
    transition_in: Option<Transition>,
    #[serde(default)]
    clear_transition: bool,
    canvas: Option<Canvas>,
    captions: Option<Vec<Caption>>,
    asset_id: Option<Uuid>,
    #[serde(default)]
    caption_mode: subtitles::Mode,
    overlays: Option<Vec<OverlayInput>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Append,
    RemoveRange,
    RemoveCaption,
    RemoveOverlay,
    RemoveRanges,
    KeepRange,
    Mix,
    Split,
    Move,
    Remove,
    SetClip,
    Canvas,
    Captions,
    GenerateCaptions,
    Overlays,
}

async fn edit(State(app): State<Arc<App>>, Path(id): Path<Uuid>, Json(body): Json<ManualEdit>) -> ApiResult<(StatusCode, Json<Project>)> {
    let workspace = workspace(&app, id).await?;
    let write = workspace.acquire_turn_writer().map_err(ApiError::conflict)?;
    let needs_filmcraft = std::env::var("CUTLINE_ENGINE").ok().as_deref() == Some("filmcraft")
        && !matches!(body.action, Action::Mix);
    if (needs_filmcraft && !app.health.filmcraft) || !app.health.ffmpeg || !app.health.ffprobe {
        return Err(ApiError::unavailable("剪辑需要 FFmpeg 和 FFprobe"));
    }
    let project = workspace.snapshot().await;
    if project.current != body.expected_revision {
        return Err(ApiError::conflict("版本已变化，请重新选择"));
    }
    if let Some(selection) = body.selection { project.validate_selection(selection).map_err(ApiError::bad)?; }
    let mut edit_canvas = None;
    let mut edit_captions = None;
    let mut edit_overlays = None;
    let mut edit_mix = None;
    let mut caption_ops = Vec::new();
    let mut overlay_ops = Vec::new();
    let (description, operations) = match body.action {
        Action::Append => match (body.selection, body.mix.is_some()) {
            (Some(Selection::Source { asset_id, start_frame, end_frame }), false) => (
                "添加到时间线",
                vec![Operation::Append {
                    asset_id: asset_id.to_string(), in_frame: start_frame, out_frame: end_frame,
                    scale: 1.0, focus_x: 50, focus_y: 50, speed: 1.0, gain_db: 0.0, transition_in: None,
                }],
            ),
            _ => return Err(ApiError::bad("操作与选区类型不符")),
        },
        Action::RemoveCaption => {
            let Some(Selection::Caption { caption_id, .. }) = body.selection else {
                return Err(ApiError::bad("请选择要删除的字幕"));
            };
            caption_ops.push(project::CaptionOp::Remove { id: caption_id.to_string() });
            ("删除字幕", Vec::new())
        }
        Action::RemoveOverlay => {
            let Some(Selection::Overlay { overlay_id, .. }) = body.selection else {
                return Err(ApiError::bad("请选择要删除的叠画"));
            };
            overlay_ops.push(project::OverlayOp::Remove { id: overlay_id.to_string() });
            ("删除叠画", Vec::new())
        }
        Action::RemoveRange => match (body.selection, body.mix.is_some()) {
            (Some(Selection::Timeline { start_frame, end_frame, .. }), false) =>
                ("删除选区", vec![Operation::RemoveRange { start_frame, end_frame }]),
            _ => return Err(ApiError::bad("操作与选区类型不符")),
        },
        Action::RemoveRanges => {
            if body.ranges.is_empty() {
                return Err(ApiError::bad("请指定要删除的区间"));
            }
            ("批量删除区间", vec![Operation::RemoveRanges { ranges: body.ranges }])
        }
        Action::KeepRange => match (body.selection, body.mix.is_some()) {
            (Some(Selection::Timeline { start_frame, end_frame, .. }), false) =>
                ("仅保留选区", vec![Operation::KeepRange { start_frame, end_frame }]),
            _ => return Err(ApiError::bad("操作与选区类型不符")),
        },
        Action::Mix => match (body.selection, body.mix) {
            (None, Some(mix)) => {
                edit_mix = Some(mix);
                ("调整混音", Vec::new())
            }
            _ => return Err(ApiError::bad("操作与选区类型不符")),
        },
        Action::Split => {
            let frame = body.frame.ok_or_else(|| ApiError::bad("请指定分割帧"))?;
            ("分割片段", vec![Operation::Split { frame }])
        }
        Action::Move => {
            let clip_id = body.clip_id.ok_or_else(|| ApiError::bad("请指定要移动的片段"))?;
            ("调整片段顺序", vec![Operation::Move {
                clip_id: clip_id.to_string(),
                after_clip_id: body.after_clip_id.map(|id| id.to_string()),
            }])
        }
        Action::Remove => {
            let clip_id = body.clip_id.ok_or_else(|| ApiError::bad("请指定要删除的片段"))?;
            ("删除片段", vec![Operation::Remove { clip_id: clip_id.to_string() }])
        }
        Action::SetClip => {
            let clip_id = body.clip_id.ok_or_else(|| ApiError::bad("请指定要调整的片段"))?;
            (
                "调整片段参数",
                vec![Operation::SetClip {
                    clip_id: clip_id.to_string(),
                    scale: body.scale,
                    focus_x: body.focus_x,
                    focus_y: body.focus_y,
                    speed: body.speed,
                    gain_db: body.gain_db,
                    transition_in: body.transition_in,
                    clear_transition: body.clear_transition,
                }],
            )
        }
        Action::Canvas => {
            edit_canvas = Some(body.canvas.ok_or_else(|| ApiError::bad("请指定画幅"))?);
            ("切换画幅", Vec::new())
        }
        Action::GenerateCaptions => {
            let asset = body.asset_id.ok_or_else(|| ApiError::bad("请选择已转写的素材"))?;
            edit_captions = Some(subtitles::from_cache(&workspace, &project, asset, body.caption_mode)
                .await.map_err(ApiError::bad)?);
            let label = match body.caption_mode {
                subtitles::Mode::Merge => "补充字幕",
                subtitles::Mode::Replace => "更新素材字幕",
                subtitles::Mode::Rebuild => "重新生成全部对白字幕",
            };
            (label, Vec::new())
        }
        Action::Captions => {
            edit_captions = Some(body.captions.ok_or_else(|| ApiError::bad("请提供字幕列表"))?);
            ("更新字幕", Vec::new())
        }
        Action::Overlays => {
            edit_overlays = Some(body.overlays.ok_or_else(|| ApiError::bad("请提供叠画列表"))?);
            ("更新多轨画面", Vec::new())
        }
    };
    let turn = Turn::new(description.into(), body.selection, None);
    let revision = project::plan(&project, &turn, Edit {
        expected_revision: body.expected_revision.map(|id| id.to_string()),
        operations,
        mix: edit_mix,
        cue_ops: Vec::new(),
        source_gain_db: None,
        duck_music: None,
        canvas: edit_canvas,
        overlays: edit_overlays,
        overlay_ops,
        captions: edit_captions,
        caption_ops,
    }).map_err(ApiError::bad)?;
    if let Err(error) = protection::validate_planned_child(&workspace, &project, &revision) {
        return Err(ApiError::conflict(format!("保护区域拒绝：{error}")));
    }
    let cancel = CancellationToken::new();
    let started = workspace.begin(turn.clone(), cancel.clone()).await.map_err(ApiError::internal)?;
    let cleanup = install_turn_writer(turn.id, write);
    tokio::spawn(async move {
        let _cleanup = cleanup;
        let task = agent::render(&app.engines, &workspace, &project, revision);
        agent::run(&workspace, turn.id, cancel, task).await;
    });
    Ok((StatusCode::ACCEPTED, Json(started)))
}

async fn speech_register_index(
    State(app): State<Arc<App>>,
    Path(id): Path<Uuid>,
    body: Bytes,
) -> Result<(StatusCode, Json<SpeechIndexRegistrationOutcome>), SpeechApiError> {
    let workspace = speech_workspace(&app, id).await?;
    let registration = parse_speech_index_registration_body(&body)
        .map_err(|error| SpeechApiError::application(error, &workspace))?;
    let project = workspace.snapshot().await;
    let outcome = register_speech_index(&workspace, &project, registration)
        .map_err(|error| SpeechApiError::application(error, &workspace))?;
    let status = if outcome.replayed {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((status, Json(outcome)))
}

async fn speech_submit_edit(
    State(app): State<Arc<App>>,
    Path(id): Path<Uuid>,
    body: Bytes,
) -> Result<(StatusCode, Json<SpeechSubmitOutcome>), SpeechApiError> {
    let workspace = speech_workspace(&app, id).await?;
    let request_value = parse_speech_request_body(&body)
        .map_err(|error| SpeechApiError::application(error, &workspace))?;
    let outcome = submit_speech_edit_value(workspace.as_ref(), &request_value)
        .await
        .map_err(|error| SpeechApiError::application(error, &workspace))?;
    let status = if outcome.replayed {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((status, Json(outcome)))
}

async fn speech_revision_records(
    State(app): State<Arc<App>>,
    Path((id, version)): Path<(Uuid, String)>,
) -> Result<Json<SpeechRevisionRecord>, SpeechApiError> {
    let workspace = speech_workspace(&app, id).await?;
    let project = workspace.snapshot().await;
    let revision_id = project.resolve_revision_id(&version).map_err(|error| {
        let application_error = SpeechApplicationError::new(
            SpeechApplicationErrorCode::RevisionNotFound,
            "$.version",
            format!("找不到剪辑版本「{}」", version.trim()),
        )
        .with_context(json!({
            "reason": "revision_not_found",
            "version": version,
            "available_versions": project.revisions.len(),
            "detail": error.to_string(),
        }));
        SpeechApiError::application(application_error, &workspace)
    })?;
    let record = load_revision_speech_records(&workspace, revision_id)
        .map_err(|error| SpeechApiError::application(error, &workspace))?
        .ok_or_else(|| {
            let application_error = SpeechApplicationError::new(
                SpeechApplicationErrorCode::RevisionNotFound,
                "$.version",
                format!("剪辑版本「{}」没有口播接缝记录", version.trim()),
            )
            .with_context(json!({
                "reason": "speech_record_not_found",
                "version": version,
                "revision_id": revision_id,
            }));
            SpeechApiError::application(application_error, &workspace)
        })?;
    Ok(Json(record))
}

struct ProtectionApiError {
    status: StatusCode,
    error: Value,
}

impl ProtectionApiError {
    fn from_error(error: ProtectionError, workspace: &Workspace) -> Self {
        let status = match error.code {
            ProtectionErrorCode::InvalidRequest => StatusCode::BAD_REQUEST,
            ProtectionErrorCode::RevisionNotFound => StatusCode::NOT_FOUND,
            ProtectionErrorCode::ProjectMismatch
            | ProtectionErrorCode::StaleRevision
            | ProtectionErrorCode::RequestConflict
            | ProtectionErrorCode::LockedRegion
            | ProtectionErrorCode::AlreadyLocked
            | ProtectionErrorCode::NotLocked
            | ProtectionErrorCode::CorruptProtection
            | ProtectionErrorCode::ProtectionInconsistent
            | ProtectionErrorCode::StoreLocked
            | ProtectionErrorCode::UnrepairableProtection => StatusCode::CONFLICT,
            ProtectionErrorCode::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let mut value = serde_json::to_value(&error).unwrap_or_else(|_| {
            json!({
                "code": error.code.as_str(),
                "path": error.path,
                "message": error.message,
                "context": error.context,
                "retryable": error.retryable,
            })
        });
        sanitize_workspace_paths(&mut value, &workspace.dir);
        Self { status, error: value }
    }

    fn plain(status: StatusCode, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            error: json!({
                "code": code,
                "path": "$.project_id",
                "message": message.into(),
                "context": {"reason": code, "retryable": false},
                "retryable": false,
            }),
        }
    }
}

impl IntoResponse for ProtectionApiError {
    fn into_response(self) -> Response {
        #[derive(Serialize)]
        struct Envelope<'a> {
            ok: bool,
            error: &'a Value,
        }
        (self.status, Json(Envelope { ok: false, error: &self.error })).into_response()
    }
}

async fn protection_workspace(app: &App, id: Uuid) -> Result<Arc<Workspace>, ProtectionApiError> {
    workspace(app, id).await.map_err(|ApiError { status, message, .. }| {
        let code = if status == StatusCode::NOT_FOUND {
            "project_not_found"
        } else {
            "storage"
        };
        ProtectionApiError::plain(status, code, message)
    })
}

async fn protection_get(
    State(app): State<Arc<App>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ProtectionApiError> {
    let workspace = protection_workspace(&app, id).await?;
    let file = protection::load_protection_file(&workspace)
        .map_err(|error| ProtectionApiError::from_error(error, &workspace))?;
    Ok(Json(json!({
        "project_id": id,
        "protection": file,
    })))
}

async fn protection_lock(
    State(app): State<Arc<App>>,
    Path(id): Path<Uuid>,
    body: Bytes,
) -> Result<(StatusCode, Json<ProtectionLockOutcome>), ProtectionApiError> {
    let workspace = protection_workspace(&app, id).await?;
    let request: ProtectionLockRequest = parse_protection_lock_request_bytes(&body)
        .map_err(|error| ProtectionApiError::from_error(error, &workspace))?;
    let outcome = protection::lock_protection(&workspace, request)
        .await
        .map_err(|error| ProtectionApiError::from_error(error, &workspace))?;
    let status = if outcome.replayed { StatusCode::OK } else { StatusCode::CREATED };
    Ok((status, Json(outcome)))
}

async fn protection_unlock(
    State(app): State<Arc<App>>,
    Path(id): Path<Uuid>,
    body: Bytes,
) -> Result<(StatusCode, Json<ProtectionUnlockOutcome>), ProtectionApiError> {
    let workspace = protection_workspace(&app, id).await?;
    let request: ProtectionLockRequest = parse_protection_lock_request_bytes(&body)
        .map_err(|error| ProtectionApiError::from_error(error, &workspace))?;
    let outcome = protection::unlock_protection(&workspace, request)
        .await
        .map_err(|error| ProtectionApiError::from_error(error, &workspace))?;
    let status = if outcome.replayed { StatusCode::OK } else { StatusCode::CREATED };
    Ok((status, Json(outcome)))
}

async fn protection_repair(
    State(app): State<Arc<App>>,
    Path(id): Path<Uuid>,
) -> Result<Json<ProtectionRepairOutcome>, ProtectionApiError> {
    let workspace = protection_workspace(&app, id).await?;
    let outcome = protection::repair_protection(&workspace)
        .await
        .map_err(|error| ProtectionApiError::from_error(error, &workspace))?;
    Ok(Json(outcome))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovalAnswer {
    id: Uuid,
    allow: bool,
}

async fn answer_approval(
    State(app): State<Arc<App>>,
    Path((id, turn)): Path<(Uuid, Uuid)>,
    Json(body): Json<ApprovalAnswer>,
) -> ApiResult<StatusCode> {
    if workspace(&app, id).await?.answer_approval(turn, body.id, body.allow).await {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::conflict("这项请求已处理或已失效"))
    }
}

async fn stop(State(app): State<Arc<App>>, Path((id, turn)): Path<(Uuid, Uuid)>) -> ApiResult<StatusCode> {
    if workspace(&app, id).await?.cancel(turn).await {
        Ok(StatusCode::ACCEPTED)
    } else {
        Err(ApiError::conflict("该轮对话已经结束"))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Activate {
    expected_revision: Option<Uuid>,
    revision: Option<Uuid>,
}

async fn activate(State(app): State<Arc<App>>, Path(id): Path<Uuid>, Json(body): Json<Activate>) -> ApiResult<Json<Project>> {
    let workspace = workspace(&app, id).await?;
    let _write = workspace.acquire().map_err(ApiError::conflict)?;
    let project = workspace.snapshot().await;
    if project.current != body.expected_revision {
        return Err(ApiError::conflict("版本已变化，请重新选择"));
    }
    if let Some(revision) = body.revision {
        project.revision(revision).map_err(ApiError::bad)?;
    }
    if let Err(error) = protection::validate_protection_consistency(&workspace, &project) {
        return Err(ApiError::conflict(format!(
            "保护记录不一致，请先修复后切换版本：{error}"
        )));
    }
    let project = workspace.update(|project| {
        project.current = body.revision;
        Ok(project.clone())
    }).await.map_err(ApiError::internal)?;
    Ok(Json(project))
}

async fn source(State(app): State<Arc<App>>, Path((id, asset)): Path<(Uuid, Uuid)>, request: Request) -> ApiResult<Response> {
    let workspace = workspace(&app, id).await?;
    let asset = workspace.read(|p| p.asset(asset).cloned()).await.map_err(ApiError::missing)?;
    serve_file(workspace.source_path(&asset), request).await
}

async fn poster(State(app): State<Arc<App>>, Path((id, asset)): Path<(Uuid, Uuid)>, request: Request) -> ApiResult<Response> {
    let workspace = workspace(&app, id).await?;
    workspace.read(|p| p.asset(asset).map(|_| ())).await.map_err(ApiError::missing)?;
    serve_file(workspace.poster_path(asset), request).await
}

async fn get_transcript(State(app): State<Arc<App>>, Path((id, asset)): Path<(Uuid, Uuid)>) -> ApiResult<Json<Option<transcribe::Transcript>>> {
    let workspace = workspace(&app, id).await?;
    workspace.read(|p| p.asset(asset).map(|_| ())).await.map_err(ApiError::missing)?;
    Ok(Json(transcribe::load_cached(&workspace.asset_transcript_path(asset)).await))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct TranscribeBody {
    language: Option<String>,
    #[serde(default)]
    force: bool,
}

async fn run_transcribe(
    State(app): State<Arc<App>>,
    Path((id, asset_id)): Path<(Uuid, Uuid)>,
    body: Option<Json<TranscribeBody>>,
) -> ApiResult<Json<transcribe::Transcript>> {
    let workspace = workspace(&app, id).await?;
    let project = workspace.snapshot().await;
    let asset = project.asset(asset_id).map_err(ApiError::missing)?;
    if !asset.has_audio {
        return Err(ApiError::bad("该素材不含原声音轨，无法转写"));
    }
    let rate = project.rate.ok_or_else(|| ApiError::bad("工程还没有帧率"))?;
    let provider = app.provider.read().await.clone();
    let opts = body.map(|b| b.0).unwrap_or_default();
    let transcript = transcribe::transcribe(
        &app.engines,
        &provider,
        &workspace.source_path(asset),
        &workspace.asset_transcript_path(asset_id),
        &workspace.dir,
        rate,
        asset.frames,
        opts.language.as_deref(),
        opts.force,
    )
    .await
    .map_err(ApiError::bad)?;
    Ok(Json(transcript))
}

async fn fcpxml(State(app): State<Arc<App>>, Path((id, version)): Path<(Uuid, Uuid)>) -> ApiResult<Response> {
    let workspace = workspace(&app, id).await?;
    let project = workspace.snapshot().await;
    let revision = project.revision(version).map_err(ApiError::missing)?;
    let xml = render::export_fcpxml(&workspace, &project, revision);
    let disposition = format!("attachment; filename=\"cutline-v{}.fcpxml\"", revision.number);
    Ok((
        [
            (header::CONTENT_TYPE, "application/xml; charset=utf-8"),
            (header::CONTENT_DISPOSITION, disposition.as_str()),
        ],
        xml,
    )
        .into_response())
}

async fn srt(State(app): State<Arc<App>>, Path((id, version)): Path<(Uuid, Uuid)>) -> ApiResult<Response> {
    let workspace = workspace(&app, id).await?;
    let project = workspace.snapshot().await;
    let revision = project.revision(version).map_err(ApiError::missing)?;
    let content = render::export_srt(revision);
    let disposition = format!("attachment; filename=\"cutline-v{}.srt\"", revision.number);
    Ok((
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CONTENT_DISPOSITION, disposition.as_str()),
        ],
        content,
    )
        .into_response())
}

async fn timeline(
    State(app): State<Arc<App>>, Path((id, kind, item)): Path<(Uuid, String, Uuid)>,
) -> ApiResult<impl IntoResponse> {
    let workspace = workspace(&app, id).await?;
    let (path, frames, rate, audio, cuts) = workspace.read(|project| Ok::<_, ApiError>(match kind.as_str() {
        "asset" => {
            let asset = project.asset(item).map_err(ApiError::missing)?;
            let rate = project.rate.ok_or_else(|| ApiError::bad("工程还没有帧率"))?;
            (workspace.source_path(asset), asset.frames, rate, asset.has_audio, asset.cuts.clone())
        }
        "version" => {
            let version = project.revision(item).map_err(ApiError::missing)?;
            let path = workspace.revision_dir(item).join("preview.mp4");
            let status = project.preview_status(item, path.is_file()).map_err(ApiError::missing)?;
            if !status.is_playable() || !path.is_file() {
                return Err(ApiError::missing(preview_unavailable_message(&status, "视频")));
            }
            let audio = !version.mix.cues.is_empty() || audio::has_timeline_audio(project, version);
            let cuts = version.clips.iter().skip(1).map(|clip| clip.start_frame).collect();
            (path, version.frames, version.rate, audio, cuts)
        }
        _ => return Err(ApiError::missing("找不到预览对象")),
    })).await?;
    // Assets and versions are immutable. Build sidecars lazily, including for old projects.
    let cache = workspace.dir.join(format!("timeline-{item}.json"));
    let data = match tokio::fs::read(&cache).await {
        Ok(data) => data,
        Err(_) => {
            let _guard = workspace.preview_lock.lock().await;
            match tokio::fs::read(&cache).await {
                Ok(data) => data,
                Err(_) => {
                    let preview = media::timeline_preview(&app.engines, &path, &workspace.dir, frames, rate, audio, &cuts)
                        .await.map_err(|_| ApiError::unavailable("无法生成缩略图"))?;
                    let bytes = serde_json::to_vec(&preview).map_err(ApiError::internal)?;
                    if let Ok(tmp) = tempfile::NamedTempFile::new_in(&workspace.dir)
                        && tokio::fs::write(tmp.path(), &bytes).await.is_ok()
                    {
                        let _ = tmp.persist(cache);
                    }
                    bytes
                }
            }
        }
    };
    Ok(([(header::CONTENT_TYPE, "application/json")], data))
}

#[derive(Deserialize)]
struct DownloadQuery {
    #[serde(default)]
    download: bool,
}

async fn version_preview(
    State(app): State<Arc<App>>,
    Path((id, version)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<PreviewStatus>> {
    let workspace = workspace(&app, id).await?;
    let status = workspace.preview_status(version).await.map_err(ApiError::missing)?;
    Ok(Json(status))
}

fn preview_unavailable_message(status: &PreviewStatus, label: &str) -> String {
    match status.state {
        PreviewState::Failed => {
            let reason = status.error.as_ref().map(|error| error.message.as_str()).unwrap_or("未知原因");
            format!("该版本预览{label}不可用：{reason}")
        }
        PreviewState::Generating => format!("该版本预览{label}正在生成中"),
        PreviewState::Pending => format!("该版本预览{label}等待生成"),
        PreviewState::Saved => format!("该版本已保存，尚未生成预览{label}"),
        PreviewState::Playable => format!("该版本预览{label}文件不存在"),
    }
}

async fn movie(
    State(app): State<Arc<App>>,
    Path((id, version)): Path<(Uuid, Uuid)>,
    Query(query): Query<DownloadQuery>,
    request: Request,
) -> ApiResult<Response> {
    let workspace = workspace(&app, id).await?;
    let number = workspace.read(|p| p.revision(version).map(|r| r.number)).await.map_err(ApiError::missing)?;
    let status = workspace.preview_status(version).await.map_err(ApiError::missing)?;
    let path = workspace.revision_dir(version).join("preview.mp4");
    if !status.is_playable() || !path.is_file() {
        return Err(ApiError::missing(preview_unavailable_message(&status, "视频")));
    }
    let mut response = serve_file(path, request).await?;
    if query.download && response.status().is_success() {
        let disposition = format!("attachment; filename=\"cutline-v{number}.mp4\"");
        response.headers_mut().insert(header::CONTENT_DISPOSITION, HeaderValue::from_str(&disposition).unwrap());
    }
    Ok(response)
}

async fn version_poster(
    State(app): State<Arc<App>>,
    Path((id, version)): Path<(Uuid, Uuid)>,
    request: Request,
) -> ApiResult<Response> {
    let workspace = workspace(&app, id).await?;
    let status = workspace.preview_status(version).await.map_err(ApiError::missing)?;
    let path = workspace.revision_dir(version).join("poster.jpg");
    if !status.is_playable() || !path.is_file() {
        return Err(ApiError::missing(preview_unavailable_message(&status, "封面")));
    }
    serve_file(path, request).await
}


// ---------------------------------------------------------------------------
// C05 review HTTP API (risk report, seam audition, trial, preview retry)
// ---------------------------------------------------------------------------

struct ReviewApiError {
    status: StatusCode,
    error: Value,
}

impl ReviewApiError {
    fn from_review(error: ReviewError, workspace: Option<&Workspace>) -> Self {
        let status = review_error_status(error.code);
        let mut value = serde_json::to_value(&error).unwrap_or_else(|_| {
            json!({
                "code": error.code.as_str(),
                "path": error.path,
                "message": error.message,
                "context": error.context,
                "retryable": error.retryable,
            })
        });
        if let Some(workspace) = workspace {
            sanitize_review_value(
                &mut value,
                workspace.dir.to_string_lossy().as_ref(),
                workspace.session_token(),
            );
        }
        Self { status, error: value }
    }
}

impl IntoResponse for ReviewApiError {
    fn into_response(self) -> Response {
        #[derive(Serialize)]
        struct Envelope<'a> {
            ok: bool,
            error: &'a Value,
        }
        (
            self.status,
            Json(Envelope {
                ok: false,
                error: &self.error,
            }),
        )
            .into_response()
    }
}

fn review_error_status(code: ReviewErrorCode) -> StatusCode {
    match code {
        ReviewErrorCode::InvalidRequest
        | ReviewErrorCode::ProjectMismatch
        | ReviewErrorCode::TrialNotHighRisk
        | ReviewErrorCode::TrialScopeRejected
        | ReviewErrorCode::TrialNoMargin
        | ReviewErrorCode::TrialNotRestorable => StatusCode::BAD_REQUEST,
        ReviewErrorCode::ProjectNotFound
        | ReviewErrorCode::RevisionNotFound
        | ReviewErrorCode::SeamNotFound
        | ReviewErrorCode::ParentRevisionMissing => StatusCode::NOT_FOUND,
        ReviewErrorCode::Conflict
        | ReviewErrorCode::RequestConflict
        | ReviewErrorCode::StaleRevision
        | ReviewErrorCode::ParentConflict
        | ReviewErrorCode::LockedRegion
        | ReviewErrorCode::CorruptProtection
        | ReviewErrorCode::TrialBudgetExhausted => StatusCode::CONFLICT,
        ReviewErrorCode::NoAudio | ReviewErrorCode::MediaMissing => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        ReviewErrorCode::PreviewFailed => StatusCode::SERVICE_UNAVAILABLE,
        ReviewErrorCode::CorruptRecord | ReviewErrorCode::Storage => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

fn sanitize_review_value(value: &mut Value, workspace_path: &str, token: &str) {
    match value {
        Value::String(text) => {
            if !workspace_path.is_empty() && text.contains(workspace_path) {
                *text = text.replace(workspace_path, "$WORKSPACE");
            }
            if !token.is_empty() && text.contains(token) {
                *text = text.replace(token, "[redacted]");
            }
        }
        Value::Array(items) => {
            for item in items {
                sanitize_review_value(item, workspace_path, token);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                sanitize_review_value(item, workspace_path, token);
            }
        }
        _ => {}
    }
}

async fn review_workspace(app: &App, id: Uuid) -> Result<Arc<Workspace>, ReviewError> {
    app.store.get(id).await.ok_or_else(|| {
        ReviewError::canonical(
            ReviewErrorCode::ProjectNotFound,
            "$.project_id",
            json!({"reason": "project_not_found", "retryable": false}),
        )
    })
}

fn review_query_params(raw: Option<&str>) -> Result<std::collections::BTreeMap<String, String>, ReviewError> {
    let mut params = std::collections::BTreeMap::new();
    let Some(raw) = raw else {
        return Ok(params);
    };
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key.is_empty()
            || key.chars().any(|ch| !ch.is_ascii_alphanumeric() && ch != '_')
            || value.chars().any(|ch| !ch.is_ascii_digit())
        {
            return Err(ReviewError::canonical(
                ReviewErrorCode::InvalidRequest,
                "$.query",
                json!({"reason": "invalid_query_parameter", "retryable": false}),
            ));
        }
        if params.insert(key.to_owned(), value.to_owned()).is_some() {
            return Err(ReviewError::canonical(
                ReviewErrorCode::InvalidRequest,
                "$.query",
                json!({"reason": "duplicate_query_parameter", "key": key, "retryable": false}),
            ));
        }
    }
    Ok(params)
}

fn query_usize(
    params: &std::collections::BTreeMap<String, String>,
    key: &str,
    default: Option<usize>,
) -> Result<Option<usize>, ReviewError> {
    match params.get(key) {
        None => Ok(default),
        Some(value) => value.parse::<usize>().map(Some).map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::InvalidRequest,
                format!("$.{key}"),
                json!({"reason": "invalid_query_parameter", "key": key, "retryable": false}),
            )
        }),
    }
}

fn reject_unknown_query_keys(
    params: &std::collections::BTreeMap<String, String>,
    allowed: &[&str],
) -> Result<(), ReviewError> {
    for key in params.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ReviewError::canonical(
                ReviewErrorCode::InvalidRequest,
                "$.query",
                json!({"reason": "unknown_query_parameter", "key": key, "retryable": false}),
            ));
        }
    }
    Ok(())
}

async fn review_seams(
    State(app): State<Arc<App>>,
    Path((id, version)): Path<(Uuid, String)>,
    RawQuery(raw): RawQuery,
) -> Result<Json<RevisionSeamReview>, ReviewApiError> {
    let workspace = review_workspace(&app, id)
        .await
        .map_err(|error| ReviewApiError::from_review(error, None))?;
    let project = workspace.snapshot().await;
    let revision_id = review::resolve_fixed_revision(&project, &version)
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    let params = review_query_params(raw.as_deref())
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    reject_unknown_query_keys(&params, &["limit", "offset"])
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    let limit = query_usize(&params, "limit", Some(review::REVIEW_PAGE_DEFAULT_LIMIT))
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?
        .unwrap_or(review::REVIEW_PAGE_DEFAULT_LIMIT);
    let offset = query_usize(&params, "offset", Some(0))
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?
        .unwrap_or(0);
    let options = review::SeamReviewOptions::default();
    let data = review::build_revision_seam_data(&workspace, &project, revision_id, &options)
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    let view = review::review_document(&data, &options, offset, limit)
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    Ok(Json(view))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewSeamsQueryRequest {
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    prior_review: Option<review::SeamPriorReviewInput>,
    #[serde(default)]
    prior_review_fingerprint: Option<String>,
    #[serde(default)]
    audio: Option<review::SeamAudioInput>,
    #[serde(default)]
    generated_for: Option<String>,
}

async fn review_seams_query(
    State(app): State<Arc<App>>,
    Path((id, version)): Path<(Uuid, String)>,
    body: Bytes,
) -> Result<Json<RevisionSeamReview>, ReviewApiError> {
    let workspace = review_workspace(&app, id)
        .await
        .map_err(|error| ReviewApiError::from_review(error, None))?;
    let project = workspace.snapshot().await;
    let revision_id = review::resolve_fixed_revision(&project, &version)
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    let parsed: ReviewSeamsQueryRequest = serde_json::from_slice(&body).map_err(|_| {
        ReviewApiError::from_review(
            ReviewError::canonical(
                ReviewErrorCode::InvalidRequest,
                "$",
                json!({"reason": "invalid_json", "retryable": false}),
            ),
            Some(&workspace),
        )
    })?;
    let limit = parsed.limit.unwrap_or(review::REVIEW_PAGE_DEFAULT_LIMIT);
    let offset = parsed.offset.unwrap_or(0);
    let options = review::SeamReviewOptions {
        audio: parsed.audio,
        prior_review: parsed.prior_review,
        prior_review_fingerprint: parsed.prior_review_fingerprint,
        generated_for: parsed.generated_for,
    };
    let data = review::build_revision_seam_data(&workspace, &project, revision_id, &options)
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    let view = review::review_document(&data, &options, offset, limit)
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    Ok(Json(view))
}

async fn review_seam(
    State(app): State<Arc<App>>,
    Path((id, version, seam_id)): Path<(Uuid, String, String)>,
) -> Result<Json<RevisionSeamReview>, ReviewApiError> {
    let workspace = review_workspace(&app, id)
        .await
        .map_err(|error| ReviewApiError::from_review(error, None))?;
    let project = workspace.snapshot().await;
    let revision_id = review::resolve_fixed_revision(&project, &version)
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    let options = review::SeamReviewOptions::default();
    let data = review::build_revision_seam_data(&workspace, &project, revision_id, &options)
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    let view = review::review_document_for_seam(&data, &options, &seam_id)
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    Ok(Json(view))
}

async fn review_seam_audition(
    State(app): State<Arc<App>>,
    Path((id, version, seam_id)): Path<(Uuid, String, String)>,
    RawQuery(raw): RawQuery,
) -> Result<Json<SeamAuditionOutcome>, ReviewApiError> {
    let workspace = review_workspace(&app, id)
        .await
        .map_err(|error| ReviewApiError::from_review(error, None))?;
    let project = workspace.snapshot().await;
    let revision_id = review::resolve_fixed_revision(&project, &version)
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    let params = review_query_params(raw.as_deref())
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    reject_unknown_query_keys(&params, &["context_ms"])
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    let context_ms = query_usize(&params, "context_ms", None)
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?
        .map(|value| u32::try_from(value).map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::InvalidRequest,
                "$.context_ms",
                json!({"reason": "invalid_context_ms", "retryable": false}),
            )
        }))
        .transpose()
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    let outcome = review::ensure_seam_audition(
        &app.engines,
        &workspace,
        revision_id,
        &seam_id,
        context_ms,
    )
    .await
    .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    Ok(Json(outcome))
}

async fn review_seam_audition_audio(
    State(app): State<Arc<App>>,
    Path((id, version, seam_id, side)): Path<(Uuid, String, String, String)>,
    RawQuery(raw): RawQuery,
) -> Result<Response, ReviewApiError> {
    let workspace = review_workspace(&app, id)
        .await
        .map_err(|error| ReviewApiError::from_review(error, None))?;
    let project = workspace.snapshot().await;
    let revision_id = review::resolve_fixed_revision(&project, &version)
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    let side = SeamAuditionSideLabel::parse(&side).ok_or_else(|| {
        ReviewApiError::from_review(
            ReviewError::canonical(
                ReviewErrorCode::InvalidRequest,
                "$.side",
                json!({"reason": "invalid_side", "retryable": false}),
            ),
            Some(&workspace),
        )
    })?;
    let params = review_query_params(raw.as_deref())
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    reject_unknown_query_keys(&params, &["context_ms"])
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    let context_ms = query_usize(&params, "context_ms", None)
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?
        .map(|value| u32::try_from(value).map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::InvalidRequest,
                "$.context_ms",
                json!({"reason": "invalid_context_ms", "retryable": false}),
            )
        }))
        .transpose()
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    let (_outcome, audio) = review::load_seam_audition_audio(
        &app.engines,
        &workspace,
        revision_id,
        &seam_id,
        side,
        context_ms,
    )
    .await
    .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    let disposition = format!(
        "inline; filename=\"cutline-seam-{}-{}.m4a\"",
        audio.seam_id, audio.side.as_str()
    );
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "audio/mp4")
        .header(header::CONTENT_DISPOSITION, disposition)
        .header("x-cutline-seam-id", audio.seam_id.as_str())
        .header("x-cutline-revision-id", audio.revision_id.to_string())
        .header("x-cutline-side", audio.side.as_str())
        .header("x-cutline-cut-marker-ms", audio.cut_marker_ms.to_string())
        .header("x-cutline-input-fingerprint", audio.input_fingerprint.as_str())
        .header("x-cutline-content-sha256", audio.content_sha256.as_str())
        .body(Body::from(audio.bytes))
        .map_err(|_| {
            ReviewApiError::from_review(
                ReviewError::canonical(
                    ReviewErrorCode::Storage,
                    "$.artifact",
                    json!({"reason": "audition_response_build_failed", "retryable": false}),
                ),
                Some(&workspace),
            )
        })?;
    response
        .headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert_with(|| HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn review_seam_trial(
    State(app): State<Arc<App>>,
    Path((id, version, seam_id)): Path<(Uuid, String, String)>,
    body: Bytes,
) -> Result<Json<SafeCorrectionTrialOutcome>, ReviewApiError> {
    let workspace = review_workspace(&app, id)
        .await
        .map_err(|error| ReviewApiError::from_review(error, None))?;
    let project = workspace.snapshot().await;
    let revision_id = review::resolve_fixed_revision(&project, &version)
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    let request: SafeCorrectionTrialRequest = serde_json::from_slice(&body).map_err(|_| {
        ReviewApiError::from_review(
            ReviewError::canonical(
                ReviewErrorCode::InvalidRequest,
                "$",
                json!({"reason": "invalid_json", "retryable": false}),
            ),
            Some(&workspace),
        )
    })?;
    if request.project_id != id {
        return Err(ReviewApiError::from_review(
            ReviewError::canonical(
                ReviewErrorCode::ProjectMismatch,
                "$.project_id",
                json!({"reason": "project_id_mismatch", "retryable": false}),
            ),
            Some(&workspace),
        ));
    }
    // Path revision must name the same fixed revision as the request parent.
    let requested_parent = review::resolve_fixed_revision(&project, &request.expected_revision)
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    if requested_parent != revision_id {
        return Err(ReviewApiError::from_review(
            ReviewError::canonical(
                ReviewErrorCode::ProjectMismatch,
                "$.expected_revision",
                json!({"reason": "revision_path_mismatch", "retryable": false}),
            ),
            Some(&workspace),
        ));
    }
    if request.seam_id != seam_id {
        return Err(ReviewApiError::from_review(
            ReviewError::canonical(
                ReviewErrorCode::InvalidRequest,
                "$.seam_id",
                json!({"reason": "seam_path_mismatch", "retryable": false}),
            ),
            Some(&workspace),
        ));
    }
    let outcome = review::run_safe_correction_trial(&workspace, request)
        .await
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    Ok(Json(outcome))
}

async fn review_preview_retry(
    State(app): State<Arc<App>>,
    Path((id, version)): Path<(Uuid, String)>,
) -> Result<Json<review::PreviewRetryOutcome>, ReviewApiError> {
    let workspace = review_workspace(&app, id)
        .await
        .map_err(|error| ReviewApiError::from_review(error, None))?;
    let project = workspace.snapshot().await;
    let revision_id = review::resolve_fixed_revision(&project, &version)
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    let outcome = review::retry_revision_preview(&app.engines, &workspace, id, revision_id)
        .await
        .map_err(|error| ReviewApiError::from_review(error, Some(&workspace)))?;
    Ok(Json(outcome))
}

async fn serve_file(path: PathBuf, request: Request) -> ApiResult<Response> {
    let response = ServeFile::new(path).oneshot(request).await.map_err(ApiError::internal)?;
    Ok(response.into_response())
}

async fn workspace(app: &App, id: Uuid) -> ApiResult<Arc<Workspace>> {
    app.store.get(id).await.ok_or_else(|| ApiError::missing("找不到该项目"))
}

type ApiResult<T> = Result<T, ApiError>;

struct ApiError {
    status: StatusCode,
    message: String,
    code: Option<&'static str>,
}

impl ApiError {
    fn new(status: StatusCode, message: impl ToString) -> Self {
        Self { status, message: message.to_string(), code: None }
    }

    fn with_code(status: StatusCode, code: &'static str, message: impl ToString) -> Self {
        Self { status, message: message.to_string(), code: Some(code) }
    }

    fn bad(message: impl ToString) -> Self { Self::new(StatusCode::BAD_REQUEST, message) }
    fn missing(message: impl ToString) -> Self { Self::new(StatusCode::NOT_FOUND, message) }
    fn conflict(message: impl ToString) -> Self { Self::new(StatusCode::CONFLICT, message) }
    fn unavailable(message: impl ToString) -> Self { Self::new(StatusCode::SERVICE_UNAVAILABLE, message) }

    fn multipart(error: axum::extract::multipart::MultipartError) -> Self {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            Self::new(error.status(), "单个素材不能超过 2 GiB")
        } else {
            Self::bad("素材上传不完整")
        }
    }

    fn internal(error: impl std::fmt::Display) -> Self {
        eprintln!("Cutline: {error}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "无法访问本机存储")
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self.code {
            Some(code) => {
                let error = format!("{code}: {}", self.message);
                let body = json!({
                    "error": error,
                    "code": code,
                    "message": self.message,
                });
                (self.status, Json(body)).into_response()
            }
            None => (self.status, Json(json!({"error": self.message}))).into_response(),
        }
    }
}

async fn speech_workspace(app: &App, id: Uuid) -> Result<Arc<Workspace>, SpeechApiError> {
    workspace(app, id).await.map_err(|ApiError { status, message, .. }| {
        let code = if status == StatusCode::NOT_FOUND {
            "project_not_found"
        } else {
            "storage"
        };
        SpeechApiError::plain(
            status,
            code,
            "$.project_id",
            message,
            json!({"project_id": id}),
        )
    })
}

/// Structured JSON error for the new `/speech/*` routes.
///
/// Old routes keep [`ApiError`]'s `{ "error": "<message>" }` shape unchanged.
/// The new routes return `{ "ok": false, "error": { code, path, message,
/// context, speech_error? } }`, matching the CLI JSON error convention.
struct SpeechApiError {
    status: StatusCode,
    error: Value,
}

impl SpeechApiError {
    fn plain(
        status: StatusCode,
        code: &str,
        path: &str,
        message: impl Into<String>,
        context: Value,
    ) -> Self {
        Self {
            status,
            error: json!({
                "code": code,
                "path": path,
                "message": message.into(),
                "context": context,
            }),
        }
    }

    fn application(error: SpeechApplicationError, workspace: &Workspace) -> Self {
        let status = speech_error_status(error.code);
        let mut value = serde_json::to_value(&error).unwrap_or_else(|_| {
            json!({
                "code": error.code.as_str(),
                "path": error.path,
                "message": error.message,
                "context": error.context,
            })
        });
        sanitize_workspace_paths(&mut value, &workspace.dir);
        Self { status, error: value }
    }
}

impl IntoResponse for SpeechApiError {
    fn into_response(self) -> Response {
        #[derive(Serialize)]
        struct SpeechErrorEnvelope<'a> {
            ok: bool,
            error: &'a Value,
        }
        (
            self.status,
            Json(SpeechErrorEnvelope {
                ok: false,
                error: &self.error,
            }),
        )
            .into_response()
    }
}

/// Stable HTTP status mapping for application speech error codes.
///
/// - 400: invalid_request, invalid_snapshot, invalid_timing,
///   asset_mapping_missing, asset_mapping_invalid, invalid_plan
/// - 404: unknown_snapshot, revision_not_found
/// - 409: stale_snapshot, stale_revision, conflict, locked_region,
///   snapshot_conflict, project_mismatch, store_locked (writer busy)
/// - 500: corrupt_record, storage
fn speech_error_status(code: SpeechApplicationErrorCode) -> StatusCode {
    use SpeechApplicationErrorCode as Code;
    match code {
        Code::InvalidRequest
        | Code::InvalidSnapshot
        | Code::InvalidTiming
        | Code::AssetMappingMissing
        | Code::AssetMappingInvalid
        | Code::InvalidPlan => StatusCode::BAD_REQUEST,
        Code::UnknownSnapshot | Code::RevisionNotFound => StatusCode::NOT_FOUND,
        Code::ProjectMismatch
        | Code::StaleRevision
        | Code::StaleSnapshot
        | Code::LockedRegion
        | Code::Conflict
        | Code::StoreLocked
        | Code::SnapshotConflict => StatusCode::CONFLICT,
        Code::CorruptRecord | Code::Storage => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn sanitize_workspace_paths(value: &mut Value, workspace_dir: &std::path::Path) {
    fn walk(value: &mut Value, raw: &str) {
        match value {
            Value::String(text) => {
                if text.contains(raw) {
                    *text = text.replace(raw, "$WORKSPACE");
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, raw);
                }
            }
            Value::Object(map) => {
                for item in map.values_mut() {
                    walk(item, raw);
                }
            }
            _ => {}
        }
    }
    let raw = workspace_dir.to_string_lossy();
    if !raw.is_empty() {
        walk(value, raw.as_ref());
    }
}

#[cfg(test)]
mod drop_tests {
    use super::*;

    #[tokio::test]
    async fn desktop_drop_only_imports_native_files_and_consumes_the_batch_once() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(&tmp.path().join("data")).unwrap();
        let id = store.create("拖放".into()).await.unwrap().id;
        let image = tmp.path().join("图 1.PNG");
        image::RgbImage::new(16, 12).save(&image).unwrap();
        let invalid = tmp.path().join("笔记.txt");
        std::fs::write(&invalid, "private").unwrap();
        let old = store.stage_desktop_drop(std::slice::from_ref(&image));
        let token = store.stage_desktop_drop(&[invalid.clone(), image.clone()]);
        let app = Arc::new(App {
            store,
            engines: Engines::from_env(),
            health: EngineStatus { filmcraft: false, ffmpeg: false, ffprobe: false },
            provider: RwLock::new(Provider::from_env().unwrap()),
            pi: None,
        });
        let router = routes(app.clone(), 12345);
        let send = |body: Value, origin: &str| {
            let request = Request::post(format!("/api/projects/{id}/drop"))
                .header(header::HOST, "127.0.0.1:12345")
                .header(header::ORIGIN, origin)
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-cutline-client", "local")
                .body(Body::from(body.to_string()))
                .unwrap();
            router.clone().oneshot(request)
        };
        let local = "http://127.0.0.1:12345";
        let claim = json!({ "token": token });
        assert_eq!(send(claim.clone(), "https://example.com").await.unwrap().status(), StatusCode::FORBIDDEN);
        assert_eq!(send(json!({"token":old}), local).await.unwrap().status(), StatusCode::CONFLICT);
        assert_eq!(send(json!({"token":token,"path":image}), local).await.unwrap().status(), StatusCode::UNPROCESSABLE_ENTITY);
        let response = send(claim.clone(), local).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let result: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result["project"]["artwork"][0]["name"], "图 1.PNG");
        assert_eq!(result["errors"].as_array().unwrap().len(), 1);
        assert!(result["errors"][0].as_str().unwrap().starts_with("笔记.txt:"));
        assert_eq!(send(claim, local).await.unwrap().status(), StatusCode::CONFLICT);
        let workspace = app.store.get(id).await.unwrap();
        let writer = workspace.acquire().unwrap();
        let busy = json!({"token":app.store.stage_desktop_drop(std::slice::from_ref(&image))});
        assert_eq!(send(busy.clone(), local).await.unwrap().status(), StatusCode::CONFLICT);
        drop(writer);
        assert_eq!(send(busy, local).await.unwrap().status(), StatusCode::CONFLICT);
        assert_eq!(workspace.snapshot().await.artwork.len(), 1);
        assert_eq!(std::fs::read_to_string(invalid).unwrap(), "private");
        assert!(image.exists());
    }
}

#[cfg(test)]
mod prompt_selection_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prompt_accepts_legacy_and_multi_selection_wire_shapes() {
        let (asset_id, revision_id) = (Uuid::new_v4(), Uuid::new_v4());
        let first = Selection::Source { asset_id, start_frame: 0, end_frame: 10 };
        let second = Selection::Timeline { revision_id, start_frame: 0, end_frame: 20, clip_id: None };
        let legacy: Prompt = serde_json::from_value(json!({"text": "旧", "selection": first})).unwrap();
        assert_eq!((legacy.selection, legacy.additional_selections), (Some(first), vec![]));
        let plain: Prompt = serde_json::from_value(json!({"text": "无"})).unwrap();
        assert!(plain.selection.is_none() && plain.additional_selections.is_empty());
        let multi: Prompt = serde_json::from_value(json!({
            "text": "多", "selection": first, "additional_selections": [second],
            "cover": {"background": {"kind": "source", "id": asset_id, "frame": 0}, "ratio": "16:9", "title": "标题"},
            "mix_draft": {"revision_id": revision_id, "mix": {}}
        })).unwrap();
        assert_eq!(multi.additional_selections, vec![second]);
        assert!(multi.cover.is_some() && multi.mix_draft.is_some());
        let missing: Prompt = serde_json::from_value(json!({"text": "缺", "additional_selections": [second]})).unwrap();
        assert!(missing.selection.is_none() && missing.additional_selections == vec![second]);
    }

    #[tokio::test]
    async fn prompt_rejects_bad_batches_before_starting_turn() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(&temp.path().join("data")).unwrap();
        let project_id = store.create("api".into()).await.unwrap().id;
        let workspace = store.get(project_id).await.unwrap();
        let asset_id = Uuid::new_v4();
        workspace.update(|project| {
            project.assets.push(serde_json::from_value(json!({
                "id": asset_id, "name": "a", "extension": "mp4", "width": 1280, "height": 720,
                "frames": 200, "has_audio": true, "cuts": [], "samples": []
            })).unwrap());
            Ok(())
        }).await.unwrap();
        let mut provider = Provider::from_env().unwrap();
        provider.configure("mock-model", None, "sk-test").unwrap();
        let app = Arc::new(App {
            store, engines: Engines::from_env(),
            health: EngineStatus { filmcraft: false, ffmpeg: false, ffprobe: false },
            provider: RwLock::new(provider), pi: None,
        });
        let baseline = std::fs::read(workspace.dir.join("project.json")).unwrap();
        let source = |start_frame, end_frame| Selection::Source { asset_id, start_frame, end_frame };
        let too_many: Vec<_> = (1..=crate::project::MAX_SELECTIONS as i64)
            .map(|i| source(i * 10, i * 10 + 5)).collect();
        let cases = vec![
            (None, vec![source(0, 10)], "首个选区"),
            (Some(source(0, 10)), vec![source(0, 10)], "重复"),
            (Some(source(0, 10)), too_many, "最多"),
            (Some(source(0, 10)), vec![source(10, 20), source(0, 999)], "有效"),
        ];
        for (selection, additional_selections, expected) in cases {
            let result = prompt(State(app.clone()), Path(project_id), Json(Prompt {
                text: "改".into(), selection, additional_selections, cover: None, mix_draft: None,
            })).await;
            let error = match result { Ok(_) => panic!("invalid batch must be rejected"), Err(error) => error };
            assert_eq!(error.status, StatusCode::BAD_REQUEST);
            assert!(error.message.contains(expected), "{expected}: {}", error.message);
            assert!(workspace.snapshot().await.turns.is_empty(), "rejected batch must not begin a turn");
            assert_eq!(std::fs::read(workspace.dir.join("project.json")).unwrap(), baseline);
        }
    }
}
