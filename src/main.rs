mod agent;
mod api;
mod audio;
mod cover;
mod filmcraft;
mod media;
mod pi;
mod process;
mod project;
mod store;
mod time;

use std::{env, net::Ipv4Addr, path::PathBuf, sync::Arc};

use anyhow::Context;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let desktop = env::args_os().nth(1).is_some_and(|arg| arg == "--desktop");
    let port = if desktop {
        0
    } else {
        env::var("CUTLINE_PORT").unwrap_or_else(|_| "8793".into()).parse::<u16>()
            .context("CUTLINE_PORT 必须是端口号")?
    };
    let data = PathBuf::from(env::var_os("CUTLINE_DATA").unwrap_or_else(|| "data".into()));
    let store = store::Store::open(&data)?;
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
    let app_for_shutdown = app.clone();
    println!("Cutline: http://{address}");
    axum::serve(listener, api::routes(app, address.port()))
        .with_graceful_shutdown(shutdown(desktop))
        .await?;
    if let Some(pi) = &app_for_shutdown.pi {
        pi.shutdown_all().await;
    }
    Ok(())
}

async fn shutdown(desktop: bool) {
    if desktop {
        // The window owns the write end. EOF releases the project lock even on a shell crash.
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let _ = std::io::stdin().read_line(&mut String::new());
            let _ = tx.send(());
        });
        tokio::select! {
            _ = rx => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    } else {
        let _ = tokio::signal::ctrl_c().await;
    }
}
