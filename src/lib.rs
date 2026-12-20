pub mod agent;
pub mod api;
pub mod audio;
pub mod cli;
pub mod cover;
pub mod filmcraft;
pub mod media;
pub mod pi;
pub mod platform;
pub mod process;
pub mod project;
pub mod render;
pub mod store;
pub mod time;
pub mod transcribe;

use std::{future::Future, net::Ipv4Addr, path::PathBuf, sync::Arc};

use tokio::task::JoinHandle;

pub struct RunningServer {
    pub port: u16,
    pub url: String,
    pub app: Arc<api::App>,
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
