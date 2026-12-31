//! Keep browser callbacks, token refresh and credential storage in Pi itself.
//! No OAuth URLs, tokens or raw terminal output enter the local web API.
use super::{PiRuntime, probe_pi};
use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const BROWSER: &[&str] = &["openai", "google-ai-ultra", "anthropic", "openrouter"];
const KEYS: &[&str] = &[
    "openai",
    "google",
    "anthropic",
    "deepseek",
    "opencode-go",
    "opencode",
    "openrouter",
    "kimi-coding",
    "moonshotai-cn",
    "minimax-cn",
    "zai",
    "qwen-token-plan-cn",
    "xai",
    "mistral",
    "groq",
];

// Pi uses the same provider ID for a ChatGPT subscription and a metered
// OpenAI API key. Request only non-secret metadata, never --credentials.
pub(super) async fn openai_method(bin: &std::path::Path) -> Option<&'static str> {
    use std::{process::Stdio, time::Duration};
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args([
        "auth",
        "check",
        "--provider",
        "openai",
        "--json",
        "--no-refresh",
    ])
    .env("PI_OFFLINE", "1")
    .stdin(Stdio::null())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    if let Some(path) = crate::platform::augmented_path() {
        cmd.env("PATH", path);
    }
    crate::platform::configure_background_command(&mut cmd);
    let result = tokio::time::timeout(Duration::from_secs(4), cmd.output())
        .await
        .ok()?
        .ok()?;
    let info: serde_json::Value = serde_json::from_slice(&result.stdout).ok()?;
    match info["authType"].as_str()? {
        "oauth" => Some("oauth"),
        "api_key" => Some("api_key"),
        _ => None,
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Options {
    codex: bool,
    browser: &'static [&'static str],
    api_key: &'static [&'static str],
}

impl Options {
    pub(crate) fn new(pi: bool) -> Self {
        let login = pi && cfg!(target_os = "linux");
        Self {
            codex: crate::agent::codex::binary().is_some(),
            browser: if login { BROWSER } else { &[] },
            api_key: if login { KEYS } else { &[] },
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Action {
    Login {
        id: Uuid,
        provider: String,
        key: Option<String>,
    },
    Logout {
        provider: String,
    },
    Refresh,
    Cancel {
        id: Uuid,
    },
}

impl PiRuntime {
    pub(crate) fn cancel_login(&self, id: Option<Uuid>) {
        if let Some((current, cancel)) = &*self.login.lock().unwrap()
            && id.is_none_or(|target| *current == target)
        {
            cancel.cancel();
        }
    }

    pub(crate) async fn account(&self, action: Action) -> anyhow::Result<()> {
        if let Action::Cancel { id } = action {
            self.cancel_login(Some(id));
            return Ok(());
        }
        let _access = self
            .account_access
            .try_write()
            .context("请先结束当前 Pi 对话或登录操作")?;
        let mut removed = None;
        match action {
            Action::Login { id, provider, key } => {
                ensure!(
                    !self
                        .config
                        .read()
                        .await
                        .available_models
                        .iter()
                        .any(|model| model.provider == provider),
                    "该提供商已有配置，请先退出或检查本机环境变量"
                );
                if let Some(key) = &key {
                    ensure!(KEYS.contains(&provider.as_str()), "该提供商不支持 API 密钥");
                    ensure!(
                        (1..=4096).contains(&key.len())
                            && key.bytes().all(|b| b.is_ascii_graphic())
                            && !key.starts_with('!'),
                        "密钥格式无效"
                    );
                } else {
                    ensure!(
                        BROWSER.contains(&provider.as_str()),
                        "该提供商不支持浏览器登录"
                    );
                }
                let cancel = CancellationToken::new();
                *self.login.lock().unwrap() = Some((id, cancel.clone()));
                let result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(anyhow::anyhow!("已取消登录")),
                    result = self.run_auth(&provider, key.as_deref(), false) => result,
                };
                self.login.lock().unwrap().take();
                result?;
            }
            Action::Logout { provider } => {
                ensure!(
                    KEYS.contains(&provider.as_str()) || BROWSER.contains(&provider.as_str()),
                    "不支持的提供商"
                );
                self.run_auth(&provider, None, true).await?;
                removed = Some(provider);
            }
            Action::Refresh => {}
            Action::Cancel { .. } => unreachable!(),
        }
        // A live Pi RPC process caches its credentials and available models.
        self.shutdown_all().await;
        let mut config = self.config.write().await;
        if let Some(provider) = removed {
            config
                .available_models
                .retain(|item| item.provider != provider);
            if config.provider.as_ref() == Some(&provider) {
                config.model = None;
                config.provider = None;
                config.thinking_level = None;
            }
            if config.startup_provider.as_ref() == Some(&provider) {
                config.startup_provider = None;
                config.startup_model = None;
                config.startup_thinking = None;
            }
        }
        let probed = probe_pi(&self.bin)
            .await
            .context("无法刷新 Pi 模型，请重试")?;
        let method_changed = config.openai_auth != probed.openai_auth;
        config.openai_auth = probed.openai_auth;
        config.available_models = probed.available_models;
        // Suggest Pi's default first in the picker. Connecting an account
        // doesn't itself authorize a switch to a different active model.
        if let Some(index) = config.available_models.iter().position(|model| {
            Some(&model.provider) == probed.provider.as_ref()
                && Some(&model.id) == probed.model.as_ref()
        }) {
            config.available_models[..=index].rotate_right(1);
        }
        if method_changed && config.startup_provider.as_deref() == Some("openai") {
            config.startup_provider = None;
            config.startup_model = None;
            config.startup_thinking = None;
        }
        if (method_changed && config.provider.as_deref() == Some("openai"))
            || !config.available_models.iter().any(|model| {
                Some(&model.provider) == config.provider.as_ref()
                    && Some(&model.id) == config.model.as_ref()
            })
        {
            config.provider = None;
            config.model = None;
            config.thinking_level = None;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    async fn run_auth(
        &self,
        provider: &str,
        key: Option<&str>,
        logout: bool,
    ) -> anyhow::Result<()> {
        use rustix::{pty, termios};
        use std::{fs::File, process::Stdio, time::Duration};
        use tokio::{io::AsyncWriteExt, process::Command};

        // `pi auth login` requires a terminal even for browser-only login.
        // Disable echo before sending anything; the secret is never in argv,
        // environment variables, logs or an intermediate credential file.
        let flags = pty::OpenptFlags::RDWR | pty::OpenptFlags::NOCTTY | pty::OpenptFlags::CLOEXEC;
        let master = pty::openpt(flags)?;
        pty::unlockpt(&master)?;
        let slave = pty::ioctl_tiocgptpeer(&master, flags)?;
        let mut tty = termios::tcgetattr(&slave)?;
        tty.make_raw();
        termios::tcsetattr(&slave, termios::OptionalActions::Now, &tty)?;
        let mut terminal = tokio::fs::File::from_std(File::from(master));
        let mut cmd = Command::new(&self.bin);
        cmd.args(["auth", if logout { "logout" } else { "login" }, provider])
            .env("PI_OFFLINE", "1")
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave))
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if key.is_some() {
            cmd.arg("--api-key");
        }
        if let Some(path) = crate::platform::augmented_path() {
            cmd.env("PATH", path);
        }
        crate::platform::configure_background_command(&mut cmd);
        let mut child = cmd.spawn().context("无法启动 Pi 登录")?;
        drop(cmd);
        if let Some(key) = key {
            terminal.write_all(key.as_bytes()).await?;
            terminal.write_all(b"\r").await?;
            terminal.flush().await?;
        }
        let limit = if logout || key.is_some() { 30 } else { 300 };
        let status = tokio::time::timeout(Duration::from_secs(limit), async {
            let mut sink = tokio::io::sink();
            tokio::select! {
                status = child.wait() => status,
                _ = tokio::io::copy(&mut terminal, &mut sink) => child.wait().await,
            }
        })
        .await
        .context("登录操作超时，请重试")??;
        ensure!(
            status.success(),
            "Pi 未完成操作，请检查账号授权、登录端口或 Pi 版本（需要 1.12.0）"
        );
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    async fn run_auth(&self, _: &str, _: Option<&str>, _: bool) -> anyhow::Result<()> {
        anyhow::bail!("当前系统请通过 Pi 登录，再刷新模型")
    }
}
