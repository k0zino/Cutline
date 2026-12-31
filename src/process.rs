//! Bounded subprocess execution adapted from CutBot's `src/adapters/process.rs`.
use std::{
    cell::RefCell, ffi::OsStr, future::Future, path::Path, process::Output, process::Stdio,
    time::Duration,
};

use serde_json::Value;
use tokio::io::AsyncReadExt as _;
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
enum DiagnosticMode {
    Quiet,
    Verbose,
}

tokio::task_local! {
    static DIAGNOSTIC_MODE: DiagnosticMode;
    static REQUEST: RequestScope;
}

struct RequestScope {
    cancel: CancellationToken,
    stopped: RefCell<Vec<Child>>,
}

// An outer select! can drop run() before it polls its cancellation branch.
// Kill immediately and let the enclosing request await the exit, since an
// idle owner worker may stop driving Tokio's orphan reaper after this call.
struct RequestChild(Option<Child>);

impl Drop for RequestChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take()
            && child.id().is_some()
            && child.start_kill().is_ok()
        {
            let _ = REQUEST.try_with(|scope| scope.stopped.borrow_mut().push(child));
        }
    }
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
    let scope = RequestScope {
        cancel,
        stopped: RefCell::default(),
    };
    REQUEST
        .scope(scope, async move {
            let result = future.await;
            let stopped = REQUEST.with(|scope| scope.stopped.take());
            for mut child in stopped {
                let _ = child.wait().await;
            }
            result
        })
        .await
}

// Keep both readers in the command future so dropping it closes both pipes.
async fn read_output(child: &mut Child) -> std::io::Result<Output> {
    let mut out = child.stdout.take().expect("piped stdout");
    let mut err = child.stderr.take().expect("piped stderr");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let (status, _, _) = tokio::try_join!(
        child.wait(),
        out.read_to_end(&mut stdout),
        err.read_to_end(&mut stderr),
    )?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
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
    let cancel = REQUEST.try_with(|scope| scope.cancel.clone()).ok();
    if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
        anyhow::bail!("操作已取消");
    }
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .env_remove("OPENAI_API_KEY");
    crate::platform::configure_background_command(&mut command);

    let waited = if let Some(cancel) = cancel {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut guard = match command.spawn() {
            Ok(child) => RequestChild(Some(child)),
            Err(error) => {
                report(format!("{name}: {error}"));
                anyhow::bail!("无法启动 {name}；请检查安装路径");
            }
        };
        let child = guard.0.as_mut().expect("spawned child");
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = child.kill().await;
                anyhow::bail!("操作已取消");
            }
            result = tokio::time::timeout(limit, read_output(child)) => result,
        };
        if result.is_err() {
            let _ = child.kill().await;
        }
        if cancel.is_cancelled() {
            anyhow::bail!("操作已取消");
        }
        result
    } else {
        tokio::time::timeout(limit, command.output()).await
    };
    let output = match waited {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            report(format!("{name}: {error}"));
            anyhow::bail!("无法启动 {name}；请检查安装路径");
        }
        Err(_) => anyhow::bail!("{name} 执行超时"),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = stderr
            .lines()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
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

    #[cfg(unix)]
    #[tokio::test]
    async fn request_drains_both_pipes_while_waiting_for_exit() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input");
        let bytes = vec![42; 2 * 1024 * 1024];
        std::fs::write(&input, &bytes).unwrap();
        let output = with_cancellation(
            CancellationToken::new(),
            run(
                Path::new("sh"),
                [
                    "-c",
                    "cat \"$1\" >&2 && cat \"$1\"",
                    "sh",
                    input.to_str().unwrap(),
                ],
                Duration::from_secs(10),
            ),
        )
        .await
        .unwrap();
        assert!(output.stdout == bytes);
        assert!(output.stderr == bytes);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_request_reaps_dropped_command_before_returning() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("pid");
        let cancel = CancellationToken::new();
        let pid = with_cancellation(cancel.clone(), async {
            let command = run(
                Path::new("sh"),
                [
                    "-c",
                    "echo $$ > \"$1\"; exec sleep 30",
                    "sh",
                    marker.to_str().unwrap(),
                ],
                Duration::from_secs(10),
            );
            // Like a cancelled import, drop the in-flight future before it
            // can observe the token in its own select branch.
            tokio::select! {
                result = command => panic!("command ended before cancellation: {result:?}"),
                pid = async {
                    loop {
                        if let Ok(text) = std::fs::read_to_string(&marker)
                            && let Ok(pid) = text.trim().parse::<i32>()
                        {
                            break rustix::process::Pid::from_raw(pid).unwrap();
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                } => {
                    cancel.cancel();
                    pid
                }
            }
        })
        .await;
        // An idle owner worker may not drive this runtime again.
        assert_eq!(
            rustix::process::test_kill_process(pid),
            Err(rustix::io::Errno::SRCH)
        );
    }

    #[tokio::test]
    async fn task_local_diagnostics_can_be_captured_without_global_state() {
        let missing = Path::new("/nonexistent-cutline-process-for-test");
        // Outside scope: existing behavior (diagnostics report; here just check it errors).
        let outside = run(missing, ["--version"], Duration::from_secs(1)).await;
        assert!(outside.is_err());
        // Inside quiet scope: still errors cleanly and does not panic.
        let quiet =
            with_quiet_diagnostics(run(missing, ["--version"], Duration::from_secs(1))).await;
        assert!(quiet.is_err());
        let verbose =
            with_verbose_diagnostics(run(missing, ["--version"], Duration::from_secs(1))).await;
        assert!(verbose.is_err());
    }
}
