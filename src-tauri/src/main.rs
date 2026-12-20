#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use tauri::{RunEvent, Url, WebviewUrl, WebviewWindowBuilder, webview::DownloadEvent};
use tokio::sync::oneshot;

fn main() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("无法初始化 Cutline 异步运行时");

    let cli_args: Vec<String> = std::env::args().skip(1).collect();
    if cli_args.first().is_some_and(|a| cutline::cli::is_subcommand(a)) {
        if let Err(err) = runtime.block_on(cutline::cli::run_cli(&cli_args)) {
            eprintln!("cutline: {err:#}");
            std::process::exit(1);
        }
        return;
    }

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let data_dir = cutline::platform::default_desktop_data_dir();
    let (server, server_handle) = runtime
        .block_on(cutline::start_server(data_dir, 0, async {
            let _ = shutdown_rx.await;
        }))
        .expect("Cutline 本机服务启动失败（请检查工作区目录是否已被其他 Cutline 进程占用）");

    let start_url = Url::parse(&server.url).expect("无效的本机服务地址");
    let allowed_origin = start_url.origin();

    let app = tauri::Builder::default()
        .setup(move |app| {
            let url = start_url.clone();
            let origin = allowed_origin.clone();
            WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url))
                .title("Cutline")
                .inner_size(1440.0, 910.0)
                .min_inner_size(820.0, 590.0)
                .resizable(true)
                .on_navigation(move |target| target.origin() == origin)
                .on_download(|_webview, event| {
                    if let DownloadEvent::Requested { destination, .. } = event {
                        *destination = resolve_download_path(destination);
                    }
                    true
                })
                .build()?;
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("无法创建 Cutline 桌面窗口");

    let mut shutdown_tx = Some(shutdown_tx);
    let mut server_handle = Some(server_handle);

    app.run(move |_app_handle, event| {
        if let RunEvent::Exit = event {
            if let Some(tx) = shutdown_tx.take() {
                let _ = tx.send(());
            }
            if let Some(handle) = server_handle.take() {
                runtime.block_on(async {
                    let _ = tokio::time::timeout(Duration::from_secs(4), handle).await;
                });
            }
        }
    });
}

fn resolve_download_path(requested: &Path) -> PathBuf {
    let fallback_dir = || {
        cutline::platform::downloads_dir()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(std::env::temp_dir)
    };
    let base_dir = if requested.is_absolute() {
        requested
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(fallback_dir)
    } else {
        fallback_dir()
    };
    let _ = std::fs::create_dir_all(&base_dir);
    let file_name = requested
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("cutline-export");
    let candidate = base_dir.join(file_name);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name);
    let ext = Path::new(file_name).extension().and_then(|e| e.to_str());
    for index in 1..1000 {
        let name = match ext {
            Some(ext) => format!("{stem} ({index}).{ext}"),
            None => format!("{stem} ({index})"),
        };
        let next = base_dir.join(name);
        if !next.exists() {
            return next;
        }
    }
    candidate
}
