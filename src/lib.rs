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
    time::Duration,
};

use tokio::task::JoinHandle;
use uuid::Uuid;

pub struct RunningServer {
    pub port: u16,
    pub url: String,
    pub app: Arc<api::App>,
    owner_endpoint: PathBuf,
    workspace_owners: Arc<session::transport::owner::WorkspaceOwners>,
}

impl RunningServer {
    /// Local owner channel endpoint bound by this service instance (B07).
    ///
    /// External processes should normally discover it from the same data
    /// directory via `session::transport::owner::OwnerClient`; this accessor is
    /// for embedders/diagnostics.
    pub fn owner_endpoint(&self) -> &Path {
        &self.owner_endpoint
    }

    /// Number of workspace transactions currently queued on per-workspace
    /// operation locks. Diagnostic/test accessor; not part of the wire API.
    #[doc(hidden)]
    pub fn operation_waiter_count(&self) -> usize {
        self.workspace_owners.operation_waiter_count()
    }

    /// Open or create a project bound to `folder` and automatically index its workspace files.
    pub async fn bind_startup_workspace(&self, folder: &Path) -> anyhow::Result<Uuid> {
        let valid = workspace_sync::validate_workspace_dir(folder, self.app.store.data_dir())?;
        let app = self.app.clone();
        let owners = self.workspace_owners.clone();
        let permit = owners.transaction_permit();
        let owners_for_task = owners.clone();
        match tokio::spawn(async move {
            let _permit = permit;
            bind_startup_inner(app, owners_for_task, valid).await
        })
        .await
        {
            Ok(result) => result,
            Err(error) => Err(anyhow::anyhow!("启动绑定事务异常终止：{error}")),
        }
    }
}

async fn bind_startup_inner(
    app: Arc<api::App>,
    owners: Arc<session::transport::owner::WorkspaceOwners>,
    valid: PathBuf,
) -> anyhow::Result<Uuid> {
    use session::transport::owner::WorkspaceLeaseGuard;
    let _operation_lock = owners.lock_workspace_operation(&valid).await;
    if owners.shutdown_handle().is_cancelled() {
        // Preserve specific ownership/identity errors (e.g. workspace_busy)
        // ahead of the shutdown error, but if acquisition would succeed roll
        // it back immediately so a cancelled startup bind has zero side effects.
        return match owners.acquire_if_absent_pinned(&valid) {
            Ok((_, token)) => {
                owners.release_failed_token(&token);
                Err(anyhow::anyhow!("Cutline 服务正在关闭"))
            }
            Err(error) => Err(anyhow::Error::new(error)),
        };
    }
    let (newly_acquired, token) = owners
        .acquire_if_absent_pinned(&valid)
        .map_err(anyhow::Error::new)?;
    let mut lease_guard = WorkspaceLeaseGuard::new(owners.clone(), token);
    let workspace = match app.store.find_by_workspace_dir(&valid).await {
        Some(existing) => existing,
        None => {
            let title = valid
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.chars().filter(|c| !c.is_control()).take(64).collect::<String>())
                .unwrap_or_default();
            if !newly_acquired
                && let Err(error) = lease_guard.promote_to_ref()
            {
                lease_guard.release_failed();
                return Err(anyhow::Error::new(error));
            }
            if owners.shutdown_handle().is_cancelled() {
                lease_guard.release_failed();
                return Err(anyhow::anyhow!("Cutline 服务正在关闭"));
            }
            let created = match app.store.create(title).await {
                Ok(created) => created,
                Err(error) => {
                    lease_guard.release_failed();
                    return Err(error);
                }
            };
            match app.store.get(created.id).await {
                Some(workspace) => workspace,
                None => {
                    lease_guard.release_failed();
                    return Err(anyhow::anyhow!("创建工作区项目失败"));
                }
            }
        }
    };
    let before_snapshot = workspace.snapshot().await;
    let before_bound = before_snapshot.workspace_dir.as_deref() == Some(valid.as_path());
    let rollback = crate::application::locate::WorkspaceRollback::capture(&before_snapshot);
    match workspace.acquire() {
        Ok(guard) => {
            lease_guard.attach_writer_guard(guard);
            lease_guard.attach_cleanup(workspace.clone(), rollback);
        }
        Err(error) => {
            lease_guard.release_failed();
            return Err(error);
        }
    }
    let shutdown = owners.shutdown_handle();
    let sync_result = tokio::select! {
        biased;
        _ = shutdown.cancelled() => {
            lease_guard.rollback_and_release().await;
            return Err(anyhow::anyhow!("Cutline 服务正在关闭"));
        }
        result = workspace_sync::sync_workspace_locked(
            &app.engines,
            &workspace,
            app.store.data_dir(),
            Some(valid.clone()),
        ) => result,
    };
    match sync_result {
        Ok(_) => {
            if let Err(marker_error) =
                crate::application::locate::mark_workspace_sync_committed(&workspace)
            {
                lease_guard.rollback_and_release().await;
                return Err(anyhow::anyhow!("工作区同步完成标记异常：{marker_error}"));
            }
            match lease_guard.commit() {
                Ok(()) => Ok(workspace.snapshot().await.id),
                Err(error) => {
                    lease_guard.rollback_and_release().await;
                    Err(anyhow::Error::new(error))
                }
            }
        }
        Err(error) => {
            let currently_bound = workspace
                .read(|project| project.workspace_dir.as_deref() == Some(valid.as_path()))
                .await;
            if before_bound {
                let _ = lease_guard.restore_cleanup().await;
                match lease_guard.commit() {
                    Ok(()) => Err(error),
                    Err(commit_error) => {
                        lease_guard.release_failed();
                        Err(anyhow::Error::new(commit_error))
                    }
                }
            } else if currently_bound {
                let restored = lease_guard.restore_cleanup().await;
                if restored {
                    lease_guard.release_failed();
                    Err(error)
                } else {
                    match lease_guard.commit() {
                        Ok(()) => Err(error),
                        Err(commit_error) => {
                            lease_guard.release_failed();
                            Err(anyhow::Error::new(commit_error))
                        }
                    }
                }
            } else {
                lease_guard.release_failed();
                Err(error)
            }
        }
    }
}

/// Start the local Cutline HTTP/SSE service on `127.0.0.1:<port>`.
///
/// The service owns the unique Store for `data_dir` (`.lock`) and also binds
/// the trusted local owner channel derived from that canonical data directory
/// (Unix domain socket under a private directory; Windows restricted named pipe
/// static-only/unverified). External read-only requests reuse this Store
/// without opening it again. No new TCP listener is created for the owner
/// channel. Returns the bound server metadata and a join handle that resolves
/// once `shutdown` completes and the owner endpoint/threads are released.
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
    api::accounts::restore(&app).await;
    let owner_server = match session::transport::owner::OwnerServer::start(app.clone()) {
        Ok(server) => server,
        Err(error) => {
            if let Some(pi) = &app.pi {
                pi.shutdown_all().await;
            }
            return Err(anyhow::Error::new(error).context("启动本机服务通道失败"));
        }
    };
    let owner_endpoint = owner_server.endpoint().to_path_buf();
    let owner_shutdown = owner_server.shutdown_handle();
    let workspace_owners = owner_server.workspace_owners();
    let wait_owners = workspace_owners.clone();
    let shutdown_transactions = workspace_owners.shutdown_handle();
    let shutdown_transactions_after = workspace_owners.shutdown_handle();
    let info = RunningServer {
        port: address.port(),
        url: format!("http://{address}"),
        app: app.clone(),
        owner_endpoint,
        workspace_owners,
    };
    let router = api::routes(app.clone(), address.port());
    let shutdown_pi = app.pi.clone();
    let handle = tokio::spawn(async move {
        let result = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                shutdown.await;
                if let Some(pi) = &shutdown_pi { pi.cancel_login(None); }
                shutdown_transactions.cancel();
            })
            .await;
        // Always cancel and drain detached workspace transactions before
        // tearing down the owner server/runtime so disk state is either a
        // complete committed binding or a complete rollback.
        shutdown_transactions_after.cancel();
        let drained = wait_owners.wait_for_transactions(Duration::from_secs(30)).await;
        if !drained {
            eprintln!("Cutline: 等待进行中的 workspace 事务停机超时");
        }
        if let Some(pi) = &app.pi {
            pi.shutdown_all().await;
        }
        owner_shutdown.shutdown();
        let owner_result = tokio::task::spawn_blocking(move || owner_server.shutdown_and_join()).await;
        result?;
        match owner_result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                return Err(anyhow::Error::new(error).context("关闭本机服务通道失败"));
            }
            Err(error) => {
                return Err(anyhow::anyhow!("等待本机服务通道关闭失败：{error}"));
            }
        }
        Ok(())
    });
    Ok((info, handle))
}
