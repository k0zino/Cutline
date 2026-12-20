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
    println!("Cutline: {}", server.url);
    if open && !desktop {
        cutline::platform::open_browser(&server.url);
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
