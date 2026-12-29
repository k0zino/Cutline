//! Bounded subprocess execution adapted from CutBot's `src/adapters/process.rs`.
use std::{ffi::OsStr, future::Future, path::Path, process::Output, process::Stdio, time::Duration};

use serde_json::Value;
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
enum DiagnosticMode {
    Quiet,
    Verbose,
}

tokio::task_local! {
    static DIAGNOSTIC_MODE: DiagnosticMode;
    /// Task-local cancellation token set by request/job handlers so child
    /// processes spawned during that request are terminated and reaped.
    static CANCEL_TOKEN: Option<CancellationToken>;
}

/// Run `future` with subprocess failure diagnostics suppressed (task-local,
/// not process-global). Used by MCP requests when `--verbose` is off.
pub async fn with_quiet_diagnostics<F: Future>(future: F) -> F::Output {
    DIAGNOSTIC_MODE.scope(DiagnosticMode::Quiet, future).await
}

/// Run `future` while routing subprocess diagnostics to stderr with an MCP
/// prefix. Used by MCP requests when `--verbose` is on.
pub async fn with_verbose_diagnostics<F: Future>(future: F) -> F::Output {
    DIAGNOSTIC_MODE.scope(DiagnosticMode::Verbose, future).await
}

/// Run `future` with a task-local cancellation token consulted by [`run`] /
/// [`json`]. All descendant awaits in the same task share the token; dropping
/// a cancelled command kills and reaps its child process before returning.
pub async fn with_cancellation<F: Future>(cancel: CancellationToken, future: F) -> F::Output {
    CANCEL_TOKEN.scope(Some(cancel), future).await
}

fn current_cancel() -> Option<CancellationToken> {
    CANCEL_TOKEN.try_with(|token| token.clone()).ok().flatten()
}

fn report(message: String) {
    match DIAGNOSTIC_MODE.try_with(|mode| *mode) {
        Ok(DiagnosticMode::Quiet) => {}
        Ok(DiagnosticMode::Verbose) => eprintln!("Cutline MCP media diagnostic: {message}"),
        Err(_) => eprintln!("{message}"),
    }
}

pub async fn run(
    program: &Path,
    args: impl IntoIterator<Item: AsRef<OsStr>>,
    limit: Duration,
) -> anyhow::Result<Output> {
    let name = program.file_name().unwrap_or_default().to_string_lossy();
    let cancel = current_cancel();
    if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
        anyhow::bail!("操作已取消");
    }
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::null()).kill_on_drop(true).env_remove("OPENAI_API_KEY");
    crate::platform::configure_background_command(&mut command);

    let output = if let Some(cancel) = cancel {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                report(format!("{name}: {error}"));
                anyhow::bail!("无法启动 {name}；请检查安装路径");
            }
        };
        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let mut stdout_task = tokio::spawn(async move {
            let mut bytes = Vec::new();
            if let Some(pipe) = stdout_pipe.as_mut() {
                let _ = pipe.read_to_end(&mut bytes).await;
            }
            bytes
        });
        let mut stderr_task = tokio::spawn(async move {
            let mut bytes = Vec::new();
            if let Some(pipe) = stderr_pipe.as_mut() {
                let _ = pipe.read_to_end(&mut bytes).await;
            }
            bytes
        });
        let cancel_for_wait = cancel.clone();
        let status = tokio::select! {
            biased;
            _ = cancel_for_wait.cancelled() => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                let _ = tokio::time::timeout(Duration::from_secs(1), &mut stdout_task).await;
                let _ = tokio::time::timeout(Duration::from_secs(1), &mut stderr_task).await;
                anyhow::bail!("操作已取消");
            }
            waited = tokio::time::timeout(limit, child.wait()) => match waited {
                Ok(Ok(status)) => status,
                Ok(Err(error)) => {
                    let _ = tokio::time::timeout(Duration::from_secs(1), &mut stdout_task).await;
                    let _ = tokio::time::timeout(Duration::from_secs(1), &mut stderr_task).await;
                    report(format!("{name}: {error}"));
                    anyhow::bail!("无法启动 {name}；请检查安装路径");
                }
                Err(_) => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    let _ = tokio::time::timeout(Duration::from_secs(1), &mut stdout_task).await;
                    let _ = tokio::time::timeout(Duration::from_secs(1), &mut stderr_task).await;
                    anyhow::bail!("{name} 执行超时");
                }
            }
        };
        let stdout = match stdout_task.await {
            Ok(bytes) => bytes,
            Err(_) => Vec::new(),
        };
        let stderr = match stderr_task.await {
            Ok(bytes) => bytes,
            Err(_) => Vec::new(),
        };
        if cancel.is_cancelled() {
            anyhow::bail!("操作已取消");
        }
        Output { status, stdout, stderr }
    } else {
        match tokio::time::timeout(limit, command.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => {
                report(format!("{name}: {error}"));
                anyhow::bail!("无法启动 {name}；请检查安装路径");
            }
            Err(_) => anyhow::bail!("{name} 执行超时"),
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = stderr.lines().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
        report(format!("{name}: {}\n{tail}", output.status));
        anyhow::bail!("{name} 执行失败");
    }
    Ok(output)
}

pub async fn json(
    program: &Path,
    args: impl IntoIterator<Item: AsRef<OsStr>>,
    limit: Duration,
) -> anyhow::Result<Value> {
    let output = run(program, args, limit).await?;
    serde_json::from_slice(&output.stdout).map_err(|_| anyhow::anyhow!("引擎没有返回有效的 JSON"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn task_local_diagnostics_can_be_captured_without_global_state() {
        let missing = Path::new("/nonexistent-cutline-process-for-test");
        // Outside scope: existing behavior (diagnostics report; here just check it errors).
        let outside = run(missing, ["--version"], Duration::from_secs(1)).await;
        assert!(outside.is_err());
        // Inside quiet scope: still errors cleanly and does not panic.
        let quiet = with_quiet_diagnostics(run(missing, ["--version"], Duration::from_secs(1))).await;
        assert!(quiet.is_err());
        let verbose = with_verbose_diagnostics(run(missing, ["--version"], Duration::from_secs(1))).await;
        assert!(verbose.is_err());
    }
}
