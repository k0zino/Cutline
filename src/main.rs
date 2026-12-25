use std::{env, path::PathBuf};

use anyhow::Context;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    if let Some(first) = args.first()
        && cutline::cli::is_subcommand(first)
    {
        return cutline::cli::run_cli(&args).await;
    }
    let desktop = args.iter().any(|arg| arg == "--desktop");
    let open = args.iter().any(|arg| arg == "--open");
    let startup_folder = args
        .iter()
        .find(|arg| !arg.starts_with('-'))
        .map(|raw| cutline::workspace_sync::expand_user_path(raw));
    let port = if desktop {
        0
    } else {
        env::var("CUTLINE_PORT")
            .unwrap_or_else(|_| "8793".into())
            .parse::<u16>()
            .context("CUTLINE_PORT 必须是端口号")?
    };
    let data = env::var_os("CUTLINE_DATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            if desktop {
                cutline::platform::default_desktop_data_dir()
            } else {
                PathBuf::from("data")
            }
        });
    let (server, handle) = cutline::start_server(data, port, shutdown(desktop)).await?;
    let launch_url = if let Some(folder) = &startup_folder {
        let pid = server
            .bind_startup_workspace(folder)
            .await
            .with_context(|| format!("无法加载工作区目录：{}", folder.display()))?;
        format!("{}/?project={pid}", server.url)
    } else {
        server.url.clone()
    };
    println!("Cutline: {}", server.url);
    if open && !desktop {
        cutline::platform::open_browser(&launch_url);
    }
    handle.await??;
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
