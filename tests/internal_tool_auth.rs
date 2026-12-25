//! T06-B：无活动 Pi 回合时直接调用应用函数，并保留旧内部 HTTP 入口的令牌与活动回合校验。

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use cutline::{
    agent::Provider,
    api,
    application::inspect::{
        InspectProjectContent, InspectProjectRequest, ProjectContext, inspect_project,
    },
    media::{EngineStatus, Engines},
    project::{Status, Turn},
    store::{Store, Workspace},
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

async fn tool_request(
    router: &Router,
    port: u16,
    project_id: Uuid,
    token: Option<&str>,
    body: &Value,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(format!("/api/projects/{project_id}/internal/tool"))
        .header(header::HOST, format!("127.0.0.1:{port}"))
        .header("x-cutline-client", "local")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header("x-cutline-internal-token", token);
    }
    let request = builder
        .body(Body::from(body.to_string()))
        .expect("build internal tool request");
    let response = router.clone().oneshot(request).await.expect("router request");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read response body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
async fn direct_application_call_needs_no_turn_while_internal_http_keeps_auth() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = Store::open(&temp.path().join("data")).expect("open store");
    let created = store.create("T06-B 鉴权验收".into()).await.expect("create project");
    let project_id = created.id;
    let workspace: Arc<Workspace> = store.get(project_id).await.expect("workspace");

    // 1) Direct application call in a test with no active Pi turn and no session token.
    let snapshot = workspace.snapshot().await;
    assert!(snapshot.turns.is_empty());
    assert_eq!(snapshot.revisions.len(), 0);
    let direct = inspect_project(
        ProjectContext::new(&workspace, &snapshot),
        &InspectProjectRequest { compact: true, detail: None },
    );
    assert_eq!(direct.summary, "0 个素材 · 0 个片段");
    let InspectProjectContent::CompactText(text) = direct.content else {
        panic!("compact inspect returns text");
    };
    assert!(text.contains("Assets: (none)"));
    assert!(text.contains("Timeline: empty (expected_revision: null)"));
    assert!(workspace.snapshot().await.turns.is_empty());
    assert_eq!(workspace.snapshot().await.revisions.len(), 0);

    // 2) Old internal HTTP route still enforces token and active-turn rules.
    let port = 40_123u16;
    let token = workspace.session_token().to_owned();
    let provider = Provider::from_env().expect("default provider config");
    let app = Arc::new(api::App {
        store,
        engines: Engines::from_env(),
        health: EngineStatus { filmcraft: false, ffmpeg: false, ffprobe: false },
        provider: tokio::sync::RwLock::new(provider),
        pi: None,
    });
    let router = api::routes(app, port);
    let body = json!({"tool": "inspect_project", "arguments": {"compact": true}});

    let (status, _) = tool_request(&router, port, project_id, None, &body).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "missing token must be rejected");

    let (status, _) = tool_request(&router, port, project_id, Some("forged-token"), &body).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "forged token must be rejected");

    let (status, _) = tool_request(&router, port, project_id, Some(&token), &body).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "valid token without active turn must be rejected");
    assert_eq!(workspace.session_token(), token, "session token must stay unchanged");

    // 3) A running Pi-like turn activates the token; inspect_project succeeds through HTTP.
    let turn = Turn::new("测试内部工具鉴权".into(), None, Some("mock-model".into()));
    let turn_id = turn.id;
    workspace
        .begin(turn, CancellationToken::new())
        .await
        .expect("begin running turn");
    let (status, value) = tool_request(&router, port, project_id, Some(&token), &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value["ok"], true);
    assert_eq!(value["summary"], "0 个素材 · 0 个片段");
    let output = value["content"][0]["text"].as_str().expect("tool text content");
    assert!(output.contains("Timeline: empty (expected_revision: null)"));
    assert_eq!(workspace.snapshot().await.revisions.len(), 0, "read-only inspect must not create a version");

    let (status, _) = tool_request(&router, port, project_id, Some("forged-token"), &body).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "forged token must still fail during an active turn");

    // 4) Finishing the turn deactivates the token again; the direct application call still works.
    workspace.finish(turn_id, Status::Done, None).await;
    let (status, _) = tool_request(&router, port, project_id, Some(&token), &body).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "token must be inactive after turn completion");
    let after = workspace.snapshot().await;
    assert_eq!(after.revisions.len(), 0);
    let direct_again = inspect_project(
        ProjectContext::new(&workspace, &after),
        &InspectProjectRequest { compact: false, detail: None },
    );
    assert!(matches!(direct_again.content, InspectProjectContent::Json(_)));
}
