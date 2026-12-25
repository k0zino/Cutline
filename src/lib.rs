pub mod agent;
pub mod api;
pub mod application;
pub mod audio;
pub mod cli;
pub mod cover;
pub mod export;
pub mod filmcraft;
pub mod media;
pub mod mcp;
pub mod pi;
pub mod platform;
pub mod preview_tasks;
pub mod process;
pub mod project;
pub mod render;
pub mod review;
pub mod session;
pub mod speech;
pub mod store;
mod subtitles;
pub mod time;
pub mod transcribe;
pub mod visual_index;
pub mod workspace_sync;

use std::{
    future::Future,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::Arc,
};

use tokio::task::JoinHandle;
use uuid::Uuid;

pub struct RunningServer {
    pub port: u16,
    pub url: String,
    pub app: Arc<api::App>,
}

impl RunningServer {
    /// Open or create a project bound to `folder` and automatically index its workspace files.
    pub async fn bind_startup_workspace(&self, folder: &Path) -> anyhow::Result<Uuid> {
        let valid = workspace_sync::validate_workspace_dir(folder, self.app.store.data_dir())?;
        let ws = if let Some(existing) = self.app.store.find_by_workspace_dir(&valid).await {
            existing
        } else {
            let title = valid
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.chars().filter(|c| !c.is_control()).take(64).collect::<String>())
                .unwrap_or_default();
            let created = self.app.store.create(title).await?;
            self.app
                .store
                .get(created.id)
                .await
                .ok_or_else(|| anyhow::anyhow!("创建工作区项目失败"))?
        };
        let _guard = ws.acquire()?;
        workspace_sync::sync_workspace_locked(&self.app.engines, &ws, self.app.store.data_dir(), Some(valid)).await?;
        Ok(ws.snapshot().await.id)
    }
}

/// Start the local Cutline HTTP/SSE service on `127.0.0.1:<port>`.
/// Returns the bound server metadata and a join handle that resolves once `shutdown` completes.
pub async fn start_server(
    data_dir: PathBuf,
    port: u16,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<(RunningServer, JoinHandle<anyhow::Result<()>>)> {
    let store = store::Store::open(&data_dir)?;
    let engines = media::Engines::from_env();
    let health = engines.status().await;
    let provider = agent::Provider::from_env()?;
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    let address = listener.local_addr()?;
    let pi = match pi::should_use_pi() {
        Some(bin) => Some(pi::PiRuntime::init(bin, store.data_dir(), address.port()).await?),
        None => None,
    };
    let app = Arc::new(api::App { store, engines, health, provider: provider.into(), pi });
    let info = RunningServer {
        port: address.port(),
        url: format!("http://{address}"),
        app: app.clone(),
    };
    let router = api::routes(app.clone(), address.port());
    let handle = tokio::spawn(async move {
        let result = axum::serve(listener, router).with_graceful_shutdown(shutdown).await;
        if let Some(pi) = &app.pi {
            pi.shutdown_all().await;
        }
        result?;
        Ok(())
    });
    Ok((info, handle))
}
