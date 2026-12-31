use std::{env, fs, sync::Arc};

use axum::{Json, extract::State, extract::rejection::JsonRejection};
use serde::{Deserialize, Serialize};

use super::{ApiError, ApiResult, App};
use crate::{
    agent::{ChatMode, codex},
    pi::{PiModelInfo, PiModelsSnapshot, auth::Action},
};

const FILE: &str = "model-choice.json";

// Store only the chosen model. Browser credentials and provider keys stay
// with their respective clients, and the direct Responses key stays in RAM.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    provider: String,
    model: String,
    thinking_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    openai_auth: Option<String>,
}

fn load(app: &App) -> Option<Choice> {
    let path = app.store.data_dir().join(FILE);
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 2048 {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

pub(super) fn clear(app: &App) -> ApiResult<()> {
    match fs::remove_file(app.store.data_dir().join(FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(ApiError::internal(e)),
        _ => Ok(()),
    }
}

pub(super) fn save(
    app: &App,
    provider: &str,
    model: &str,
    thinking: Option<&str>,
    openai_auth: Option<&str>,
) -> ApiResult<()> {
    let choice = Choice {
        provider: provider.to_owned(),
        model: model.to_owned(),
        thinking_level: thinking.map(str::to_owned),
        openai_auth: openai_auth.map(str::to_owned),
    };
    let dir = app.store.data_dir();
    let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(ApiError::internal)?;
    serde_json::to_writer(&mut temp, &choice).map_err(ApiError::internal)?;
    temp.persist(dir.join(FILE)).map_err(ApiError::internal)?;
    Ok(())
}

pub(crate) async fn restore(app: &App) {
    if ["CUTLINE_MODEL", "CUTLINE_RESPONSES_URL", "CUTLINE_RUNTIME"]
        .iter()
        .any(|name| env::var_os(name).is_some_and(|v| !v.is_empty()))
    {
        return;
    }
    let Some(saved) = load(app) else { return };
    if saved.provider == codex::ID {
        let available =
            tokio::time::timeout(std::time::Duration::from_secs(5), codex::models()).await;
        if let Ok(Ok(models)) = available
            && models.iter().any(|m| m.id == saved.model)
        {
            app.provider.write().await.chat = ChatMode::Codex(codex::Selection {
                model: saved.model,
                thinking_level: saved.thinking_level,
            });
            return;
        }
    } else if let Some(pi) = &app.pi {
        let catalog = pi.list_models().await;
        if (saved.provider != "openai" || saved.openai_auth.as_deref() == catalog.openai_auth)
            && catalog
                .models
                .iter()
                .any(|m| m.id == saved.model && m.provider == saved.provider)
            && pi
                .configure_model(
                    Some(&saved.provider),
                    &saved.model,
                    saved.thinking_level.as_deref(),
                )
                .await
                .is_ok()
        {
            return;
        }
    }
    app.provider.write().await.chat = ChatMode::Reselect;
}

pub(super) async fn codex_models() -> ApiResult<Json<Vec<PiModelInfo>>> {
    codex::models().await.map(Json).map_err(ApiError::bad)
}

pub(super) async fn update(
    State(app): State<Arc<App>>,
    body: Result<Json<Action>, JsonRejection>,
) -> ApiResult<Json<PiModelsSnapshot>> {
    // Do not reflect malformed input (possibly a key) in JSON error text.
    let Json(action) = body.map_err(|_| ApiError::bad("登录请求格式无效"))?;
    let pi = app
        .pi
        .as_ref()
        .ok_or_else(|| ApiError::unavailable("当前未使用 Pi"))?;
    let logout = match &action {
        Action::Logout { provider } => Some(provider.clone()),
        _ => None,
    };
    pi.account(action).await.map_err(ApiError::bad)?;
    if let Some(provider) = logout
        && load(&app).is_some_and(|c| c.provider == provider)
    {
        clear(&app)?;
    }
    Ok(Json(pi.list_models().await))
}
