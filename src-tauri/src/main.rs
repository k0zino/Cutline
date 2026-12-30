#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use tauri::{
    DragDropEvent, RunEvent, Url, WebviewUrl, WebviewWindowBuilder, WindowEvent,
    webview::DownloadEvent,
};
use tokio::sync::oneshot;

fn main() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("无法初始化 Cutline 异步运行时");

    let cli_args: Vec<String> = std::env::args().skip(1).collect();
    if cli_args
        .first()
        .is_some_and(|a| cutline::cli::is_subcommand(a))
    {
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
            let window = WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url))
                .title("Cutline")
                .inner_size(1440.0, 910.0)
                .min_inner_size(820.0, 590.0)
                .resizable(true)
                .on_navigation(move |target| target.origin() == origin)
                .on_download(move |_webview, event| {
                    match event {
                        DownloadEvent::Requested { url, destination } => {
                            if url.origin() != allowed_origin {
                                return false;
                            }
                            *destination = resolve_download_path(destination);
                        }
                        #[cfg(not(target_os = "linux"))]
                        DownloadEvent::Finished { path, success, .. } => {
                            let _ = _webview.eval(download_notice(success, path.as_deref()));
                        }
                        _ => {}
                    }
                    true
                })
                .build()?;
            #[cfg(target_os = "linux")]
            watch_downloads(&window)?;

            // WebKitGTK may deliver text/uri-list with an empty HTML FileList.
            // Pass only a one-use UUID to the page, never the paths or file data.
            let view = window.clone();
            window.on_window_event(move |event| {
                let WindowEvent::DragDrop(drag) = event else {
                    return;
                };
                let detail = match drag {
                    DragDropEvent::Enter { .. } => "enter".to_owned(),
                    DragDropEvent::Leave => "leave".to_owned(),
                    DragDropEvent::Drop { paths, .. } if !paths.is_empty() => {
                        server.app.store.stage_desktop_drop(paths).to_string()
                    }
                    DragDropEvent::Drop { .. } => "leave".to_owned(),
                    _ => return,
                };
                let _ = view.eval(format!(
                    "window.dispatchEvent(new CustomEvent('cutline:drop', {{detail:'{detail}'}}))"
                ));
            });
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

fn download_notice(success: bool, path: Option<&Path>) -> String {
    // macOS reports success without a path. Never infer the saved filename
    // from the URL or the currently selected cut.
    let path = path.filter(|_| success);
    let detail = serde_json::json!({
        "success": success,
        "name": path.and_then(Path::file_name).map(|n| n.to_string_lossy()),
        "directory": path.and_then(Path::parent).map(|p| p.to_string_lossy()),
    });
    format!("window.dispatchEvent(new CustomEvent('cutline:download', {{detail:{detail}}}))")
}

// Wry 0.55.1 on WebKitGTK shares a failure flag across all downloads. After
// a write failure it reports even successful retries as failed. Keep Wry's
// destination handling, but observe each WebKit download's own result.
#[cfg(target_os = "linux")]
fn watch_downloads(window: &tauri::WebviewWindow) -> tauri::Result<()> {
    use std::{cell::Cell, rc::Rc};
    use webkit2gtk::{DownloadExt, WebContextExt, WebViewExt};

    let view = window.clone();
    window.with_webview(move |platform| {
        if let Some(context) = platform.inner().context() {
            context.connect_download_started(move |_, download| {
                let failed = Rc::new(Cell::new(false));
                let flag = failed.clone();
                download.connect_failed(move |_, _| flag.set(true));
                let view = view.clone();
                download.connect_finished(move |download| {
                    let destination = download.destination();
                    let path = destination.as_deref().map(Path::new);
                    let _ = view.eval(download_notice(!failed.get(), path));
                });
            });
        }
    })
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
