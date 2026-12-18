//! Bounded subprocess execution adapted from CutBot's `src/adapters/process.rs`.
use std::{ffi::OsStr, path::Path, process::{Output, Stdio}, time::Duration};

use serde_json::Value;
use tokio::process::Command;

pub async fn run(
    program: &Path,
    args: impl IntoIterator<Item: AsRef<OsStr>>,
    limit: Duration,
) -> anyhow::Result<Output> {
    let name = program.file_name().unwrap_or_default().to_string_lossy();
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::null()).kill_on_drop(true).env_remove("OPENAI_API_KEY");
    crate::platform::configure_background_command(&mut command);
    let output = match tokio::time::timeout(limit, command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            eprintln!("{name}: {error}");
            anyhow::bail!("无法启动 {name}；请检查安装路径");
        }
        Err(_) => anyhow::bail!("{name} 执行超时"),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = stderr.lines().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
        eprintln!("{name}: {}\n{tail}", output.status);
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
