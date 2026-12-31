use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use anyhow::Context;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{Mutex, RwLock, mpsc, oneshot},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    agent,
    project::{Status, ToolStep, Turn, TurnUsage},
    store::Workspace,
};

pub(crate) mod auth;

const EXTENSION_SRC: &str = include_str!("../extensions/cutline.ts");
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const PROMPT_SRC: &str = concat!(
    include_str!("../extensions/prompt.md"), "\n", include_str!("../extensions/conversation.md"),
);
const SKILL_SRC: &str = include_str!("../extensions/SKILL.md");

#[derive(Clone, Debug, Serialize)]
pub struct PiModelInfo {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub reasoning: bool,
    pub input: Vec<String>,
    pub thinking_levels: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PiStatus {
    pub openai_auth: Option<&'static str>,
    pub model: String,
    pub provider: Option<String>,
    pub thinking_level: Option<String>,
    pub ready: bool,
    pub origin: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct PiModelsSnapshot {
    pub runtime: &'static str,
    pub provider: Option<String>,
    pub model: String,
    pub thinking_level: Option<String>,
    pub thinking_levels: Vec<String>,
    pub models: Vec<PiModelInfo>,
    pub accounts: auth::Options,
    pub openai_auth: Option<&'static str>,
}

#[derive(Clone, Debug, Default)]
struct PiConfig {
    provider: Option<String>,
    model: Option<String>,
    thinking_level: Option<String>,
    available_models: Vec<PiModelInfo>,
    openai_auth: Option<&'static str>,
    startup_provider: Option<String>,
    startup_model: Option<String>,
    startup_thinking: Option<String>,
}

impl PiConfig {
    fn status(&self) -> PiStatus {
        let model = self.model.clone().unwrap_or_default();
        let origin = self
            .provider
            .as_deref()
            .map(|p| format!("pi · {p}"))
            .unwrap_or_else(|| "pi".into());
        PiStatus {
            openai_auth: self.openai_auth.filter(|_| self.provider.as_deref() == Some("openai")),
            ready: !model.is_empty(),
            model,
            provider: self.provider.clone(),
            thinking_level: self.thinking_level.clone(),
            origin,
        }
    }

    fn current_thinking_levels(&self) -> Vec<String> {
        if let Some(m) = self.available_models.iter().find(|m| {
            self.model.as_deref() == Some(m.id.as_str())
                && (self.provider.is_none() || self.provider.as_deref() == Some(m.provider.as_str()))
        }) {
            return m.thinking_levels.clone();
        }
        vec!["off".into(), "low".into(), "medium".into(), "high".into()]
    }
}

#[derive(Clone)]
struct RuntimeAssets {
    extension: PathBuf,
    prompt: PathBuf,
    skill: PathBuf,
    bin_dir: PathBuf,
}

impl RuntimeAssets {
    fn materialize(data_dir: &Path) -> anyhow::Result<Self> {
        let root = data_dir.join(".runtime");
        let skill_dir = root.join("skills").join("cutline-editing");
        let bin_dir = root.join("bin");
        fs::create_dir_all(&skill_dir)?;
        fs::create_dir_all(&bin_dir)?;
        let extension = root.join("cutline-extension.ts");
        let prompt = root.join("prompt.md");
        let skill = skill_dir.join("SKILL.md");
        write_if_changed(&extension, EXTENSION_SRC)?;
        write_if_changed(&prompt, PROMPT_SRC)?;
        write_if_changed(&skill, SKILL_SRC)?;
        #[cfg(windows)]
        {
            write_if_changed(&bin_dir.join("cutline.cmd"), "@\"%CUTLINE_BIN%\" %*\r\n")?;
        }
        #[cfg(not(windows))]
        {
            let shim = bin_dir.join("cutline");
            write_if_changed(&shim, "#!/bin/sh\nexec \"$CUTLINE_BIN\" \"$@\"\n")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&shim, fs::Permissions::from_mode(0o755));
            }
        }
        Ok(Self { extension, prompt, skill, bin_dir })
    }
}

fn write_if_changed(path: &Path, content: &str) -> anyhow::Result<()> {
    if fs::read_to_string(path).ok().as_deref() == Some(content) {
        return Ok(());
    }
    let dir = path.parent().context("invalid runtime asset path")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut tmp, content.as_bytes())?;
    tmp.persist(path)?;
    Ok(())
}

pub fn find_binary() -> Option<PathBuf> {
    crate::platform::find_executable("CUTLINE_PI", &["pi", "pi.cmd", "pi.exe"])
}

pub fn should_use_pi() -> Option<PathBuf> {
    match env::var("CUTLINE_RUNTIME").ok().as_deref() {
        Some("responses") => return None,
        Some("pi") => return find_binary(),
        _ => {}
    }
    if env::var("CUTLINE_RESPONSES_URL").ok().is_some_and(|v| !v.trim().is_empty()) {
        return None;
    }
    find_binary()
}

pub struct PiRuntime {
    bin: PathBuf,
    assets: RuntimeAssets,
    port: u16,
    config: RwLock<PiConfig>,
    sessions: Mutex<HashMap<Uuid, Arc<PiSession>>>,
    account_access: RwLock<()>,
    login: std::sync::Mutex<Option<(Uuid, CancellationToken)>>,
}

impl PiRuntime {
    pub async fn init(bin: PathBuf, data_dir: &Path, port: u16) -> anyhow::Result<Arc<Self>> {
        let assets = RuntimeAssets::materialize(data_dir)?;
        let mut config = probe_pi(&bin).await.unwrap_or_else(|error| {
            eprintln!("Cutline: Pi 初始化探测失败（将在对话时重试）: {error:#}");
            PiConfig::default()
        });
        if let Ok(wanted) = env::var("CUTLINE_MODEL") {
            let wanted = wanted.trim();
            if !wanted.is_empty() {
                apply_model_override(&mut config, wanted);
            }
        }
        config.startup_provider = config.provider.clone();
        config.startup_model = config.model.clone();
        config.startup_thinking = config.thinking_level.clone();
        Ok(Arc::new(Self {
            bin,
            assets,
            port,
            config: RwLock::new(config),
            sessions: Mutex::new(HashMap::new()),
            account_access: RwLock::new(()),
            login: std::sync::Mutex::new(None),
        }))
    }

    pub async fn status(&self) -> PiStatus {
        self.config.read().await.status()
    }

    pub async fn list_models(&self) -> PiModelsSnapshot {
        let cfg = self.config.read().await;
        PiModelsSnapshot {
            runtime: "pi",
            provider: cfg.provider.clone(),
            model: cfg.model.clone().unwrap_or_default(),
            thinking_level: cfg.thinking_level.clone(),
            thinking_levels: cfg.current_thinking_levels(),
            models: cfg.available_models.clone(),
            accounts: auth::Options::new(true),
            openai_auth: cfg.openai_auth,
        }
    }

    pub async fn configure_model(
        &self,
        provider: Option<&str>,
        model: &str,
        thinking_level: Option<&str>,
    ) -> anyhow::Result<()> {
        let _access = self.account_access.try_read().context("正在更新登录信息，请稍后重试")?;
        let model = model.trim();
        anyhow::ensure!((1..=128).contains(&model.len()) && model != "unknown" && !model.starts_with('-'), "请选择有效的模型");
        let mut cfg = self.config.write().await;
        let resolved_provider = provider
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                cfg.available_models
                    .iter()
                    .find(|m| m.id == model)
                    .map(|m| m.provider.clone())
            })
            .or_else(|| cfg.provider.clone());
        if let Some(value) = &resolved_provider {
            anyhow::ensure!(!value.starts_with('-') && value.len() <= 128, "无效的模型提供商");
        }
        if let Some(level) = thinking_level.map(str::trim).filter(|s| !s.is_empty()) {
            anyhow::ensure!(
                matches!(level, "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"),
                "无效的思考强度"
            );
            cfg.thinking_level = Some(level.to_owned());
        }
        cfg.provider = resolved_provider;
        cfg.model = Some(model.to_owned());
        Ok(())
    }

    pub async fn reset_model(&self) {
        let mut cfg = self.config.write().await;
        cfg.provider = cfg.startup_provider.clone();
        cfg.model = cfg.startup_model.clone();
        cfg.thinking_level = cfg.startup_thinking.clone();
    }

    async fn session_for(&self, workspace: &Workspace, project_id: Uuid) -> anyhow::Result<Arc<PiSession>> {
        let mut sessions = self.sessions.lock().await;
        if let Some(existing) = sessions.get(&project_id) {
            if existing.is_alive() {
                return Ok(existing.clone());
            }
            sessions.remove(&project_id);
        }
        let cfg = self.config.read().await.clone();
        let session = PiSession::spawn(&self.bin, &self.assets, self.port, workspace, project_id, &cfg).await?;
        sessions.insert(project_id, session.clone());
        Ok(session)
    }

    pub async fn drop_session(&self, project_id: Uuid) {
        if let Some(session) = self.sessions.lock().await.remove(&project_id) {
            session.shutdown().await;
        }
    }

    pub async fn shutdown_all(&self) {
        let drained: Vec<_> = self.sessions.lock().await.drain().map(|(_, s)| s).collect();
        for session in drained {
            session.shutdown().await;
        }
    }

    pub async fn run_turn_managed(
        self: Arc<Self>,
        workspace: Arc<Workspace>,
        turn: Turn,
        cancel: CancellationToken,
    ) {
        let Ok(_access) = self.account_access.try_read() else {
            workspace.finish(turn.id, Status::Failed, Some("正在更新登录信息，请稍后再发送。".into())).await;
            return;
        };
        let project = workspace.snapshot().await;
        let project_id = project.id;
        let cfg = self.config.read().await.clone();
        if cfg.provider.as_deref() == Some("openai")
            && cfg.openai_auth.is_some()
            && auth::openai_method(&self.bin).await != cfg.openai_auth
        {
            self.drop_session(project_id).await;
            workspace.finish(turn.id, Status::Failed, Some("OpenAI 登录方式已变化，请刷新连接并重新选择模型。".into())).await;
            return;
        }

        let session = match self.session_for(&workspace, project_id).await {
            Ok(session) => session,
            Err(error) => {
                workspace.finish(turn.id, Status::Failed, Some(error.to_string())).await;
                return;
            }
        };

        let prev_fp = session.last_fingerprint.lock().await.clone();
        let (prompt, next_fp) = agent::format_pi_prompt(&workspace, &project, &turn, prev_fp.as_deref());

        let result = session.run_turn(&workspace, turn.id, prompt, &cfg, cancel.clone()).await;
        match result {
            Ok(TurnOutcome::Done) => {
                let refreshed = workspace.snapshot().await;
                *session.last_fingerprint.lock().await = Some(agent::project_fingerprint(&workspace, &refreshed));
                let _ = next_fp;
                workspace.finish(turn.id, Status::Done, None).await;
            }
            Ok(TurnOutcome::Stopped { clean }) => {
                if !clean {
                    self.drop_session(project_id).await;
                }
                workspace.finish(turn.id, Status::Stopped, Some("已停止。".into())).await;
            }
            Err(error) => {
                if !session.is_alive() {
                    self.drop_session(project_id).await;
                }
                workspace.finish(turn.id, Status::Failed, Some(error.to_string())).await;
            }
        }
    }
}

fn apply_model_override(config: &mut PiConfig, wanted: &str) {
    if let Some((provider, id)) = wanted.split_once('/') {
        config.provider = Some(provider.to_owned());
        config.model = Some(id.to_owned());
    } else if let Some(found) = config.available_models.iter().find(|m| m.id == wanted) {
        config.provider = Some(found.provider.clone());
        config.model = Some(found.id.clone());
    } else {
        config.model = Some(wanted.to_owned());
    }
}

fn extract_thinking_levels(model: &Value) -> Vec<String> {
    if let Some(efforts) = model["thinking"]["efforts"].as_array() {
        let mut levels = Vec::new();
        if model["thinking"]["requiresEffort"].as_bool() != Some(true) {
            levels.push("off".into());
        }
        for level in efforts.iter().filter_map(Value::as_str) {
            if !levels.iter().any(|existing| existing == level) {
                levels.push(level.to_owned());
            }
        }
        if !levels.is_empty() {
            return levels;
        }
    }
    if let Some(map) = model["thinkingLevelMap"].as_object() {
        let order = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
        let mut levels: Vec<String> = order
            .iter()
            .filter(|&&k| k == "off" || map.get(k).is_some_and(|v| !v.is_null()))
            .map(|&k| k.to_owned())
            .collect();
        if !levels.is_empty() {
            if model["reasoning"].as_bool() != Some(true) {
                levels.retain(|l| l == "off");
            }
            return levels;
        }
    }
    if model["reasoning"].as_bool() == Some(true) {
        vec!["off".into(), "low".into(), "medium".into(), "high".into()]
    } else {
        vec!["off".into()]
    }
}

async fn probe_pi(bin: &Path) -> anyhow::Result<PiConfig> {
    let mut cmd = Command::new(bin);
    cmd.args(["--mode", "rpc", "--no-session", "--offline", "--no-extensions"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(path) = crate::platform::augmented_path() {
        cmd.env("PATH", path);
    }
    crate::platform::configure_background_command(&mut cmd);
    let mut child = cmd.spawn().context("无法启动 Pi 进程")?;
    let mut stdin = child.stdin.take().context("缺少 Pi stdin")?;
    let stdout = child.stdout.take().context("缺少 Pi stdout")?;
    stdin
        .write_all(
            b"{\"id\":\"probe-state\",\"type\":\"get_state\"}\n\
              {\"id\":\"probe-models\",\"type\":\"get_available_models\"}\n",
        )
        .await?;
    stdin.flush().await?;
    drop(stdin);

    let mut cfg = PiConfig::default();
    let read_result = tokio::time::timeout(Duration::from_secs(12), async {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::new();
        let mut got_state = false;
        let mut got_models = false;
        while !(got_state && got_models) {
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf).await?;
            if n == 0 {
                break;
            }
            let line = trim_crlf(&buf);
            if line.is_empty() {
                continue;
            }
            let Ok(record) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            if record["type"] != "response" {
                continue;
            }
            match record["id"].as_str() {
                Some("probe-state") if record["success"] == true => {
                    got_state = true;
                    let data = &record["data"];
                    cfg.provider = data["model"]["provider"].as_str().map(str::to_owned);
                    cfg.model = data["model"]["id"].as_str().map(str::to_owned);
                    cfg.thinking_level = data["thinkingLevel"].as_str().map(str::to_owned);
                }
                Some("probe-models") if record["success"] == true => {
                    got_models = true;
                    if let Some(models) = record["data"]["models"].as_array() {
                        cfg.available_models = models
                            .iter()
                            .filter_map(|m| {
                                let id = m["id"].as_str()?.to_owned();
                                let provider = m["provider"].as_str()?.to_owned();
                                let name = m["name"].as_str().unwrap_or(&id).to_owned();
                                let reasoning = m["reasoning"].as_bool().unwrap_or(false);
                                let input = m["input"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect();
                                let thinking_levels = extract_thinking_levels(m);
                                Some(PiModelInfo { id, name, provider, reasoning, input, thinking_levels })
                            })
                            .collect();
                    }
                }
                _ => {}
            }
        }
        anyhow::ensure!(got_state && got_models, "Pi 没有返回完整的模型目录");
        Ok::<_, anyhow::Error>(())
    })
    .await;
    let _ = child.kill().await;
    let _ = child.wait().await;
    read_result.context("探测 Pi 状态超时")??;
    // Pi 1.12 returns a placeholder model with no usable credentials.
    if cfg.model.as_deref() == Some("unknown") {
        cfg.model = None;
        cfg.provider = None;
        cfg.thinking_level = None;
    }
    if cfg.available_models.iter().any(|item| item.provider == "openai") {
        cfg.openai_auth = auth::openai_method(bin).await;
    }
    Ok(cfg)
}

enum TurnOutcome {
    Done,
    Stopped { clean: bool },
}

struct AppliedModel {
    provider: Option<String>,
    model: Option<String>,
    thinking: Option<String>,
}

struct ActiveStep {
    step_id: Uuid,
    tool: String,
    command_label: String,
}

struct PiSession {
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    event_tx: Arc<Mutex<Option<mpsc::UnboundedSender<Value>>>>,
    closed: CancellationToken,
    child: Arc<Mutex<Child>>,
    applied: Mutex<AppliedModel>,
    last_fingerprint: Mutex<Option<String>>,
}

impl PiSession {
    async fn spawn(
        bin: &Path,
        assets: &RuntimeAssets,
        port: u16,
        workspace: &Workspace,
        project_id: Uuid,
        cfg: &PiConfig,
    ) -> anyhow::Result<Arc<Self>> {
        let work_dir = workspace.work_dir();
        let sessions_dir = workspace.pi_sessions_dir();
        tokio::fs::create_dir_all(&work_dir).await?;
        tokio::fs::create_dir_all(&sessions_dir).await?;

        let mut cmd = Command::new(bin);
        cmd.arg("--mode")
            .arg("rpc")
            .arg("--session-dir")
            .arg(&sessions_dir)
            .arg("--continue")
            // Other extensions could change arguments after our approval hook.
            .arg("--no-extensions")
            .arg("--extension")
            .arg(&assets.extension)
            .arg("--skill")
            .arg(&assets.skill)
            .arg("--append-system-prompt")
            .arg(&assets.prompt);

        if let (Some(provider), Some(model)) = (&cfg.provider, &cfg.model) {
            cmd.arg("--provider").arg(provider).arg("--model").arg(model);
        } else if let Some(model) = &cfg.model {
            cmd.arg("--model").arg(model);
        }
        if let Some(thinking) = &cfg.thinking_level {
            cmd.arg("--thinking").arg(thinking);
        }

        let user_ws = workspace.snapshot().await.workspace_dir;
        cmd.current_dir(&work_dir)
            .env("CUTLINE_URL", format!("http://127.0.0.1:{port}"))
            .env("CUTLINE_PROJECT_ID", project_id.to_string())
            .env("CUTLINE_INTERNAL_TOKEN", workspace.session_token())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(ws_dir) = user_ws {
            cmd.env("CUTLINE_WORKSPACE_DIR", ws_dir);
        }
        let base_path = crate::platform::augmented_path()
            .or_else(|| env::var_os("PATH"))
            .unwrap_or_default();
        let mut paths = vec![assets.bin_dir.clone()];
        if let Ok(exe) = env::current_exe() {
            cmd.env("CUTLINE_BIN", &exe);
            if let Some(exe_dir) = exe.parent() {
                paths.push(exe_dir.to_path_buf());
            }
        }
        paths.extend(env::split_paths(&base_path));
        if let Ok(joined) = env::join_paths(paths) {
            cmd.env("PATH", joined);
        }
        crate::platform::configure_background_command(&mut cmd);

        let mut child = cmd.spawn().context("无法启动 Pi RPC 子进程")?;
        let stdin = Arc::new(Mutex::new(child.stdin.take()));
        let stdout = child.stdout.take().context("缺少 Pi stdout")?;
        let stderr = child.stderr.take().context("缺少 Pi stderr")?;

        let pending: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>> = Arc::new(Mutex::new(HashMap::new()));
        let event_tx: Arc<Mutex<Option<mpsc::UnboundedSender<Value>>>> = Arc::new(Mutex::new(None));
        let closed = CancellationToken::new();

        // Drain stderr so Pi never blocks on a full pipe buffer.
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            let short = &project_id.to_string()[..8];
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end();
                        if !trimmed.is_empty() {
                            eprintln!("[pi {short}] {trimmed}");
                        }
                    }
                }
            }
        });

        // Strict LF-framed JSONL reader on stdout.
        let r_stdin = stdin.clone();
        let r_pending = pending.clone();
        let r_events = event_tx.clone();
        let r_closed = closed.clone();
        let (guard_tx, mut guard_rx) = oneshot::channel();
        tokio::spawn(async move {
            let mut guard_tx = Some(guard_tx);
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let raw = trim_crlf(&buf);
                        if raw.is_empty() {
                            continue;
                        }
                        let Ok(record) = serde_json::from_slice::<Value>(raw) else {
                            continue;
                        };
                        match record["type"].as_str() {
                            Some("extension_ui_request") => {
                                let method = record["method"].as_str().unwrap_or_default();
                                if method == "setStatus" && record["statusKey"] == "cutline:approval"
                                    && record["statusText"] == "ready-v1"
                                    && let Some(tx) = guard_tx.take()
                                {
                                    let _ = tx.send(());
                                }
                                if method == "confirm" && approval_call(&record).is_some()
                                    && let Some(tx) = r_events.lock().await.as_ref()
                                    && tx.send(record.clone()).is_ok()
                                {
                                    continue;
                                }
                                if matches!(method, "select" | "confirm" | "input" | "editor")
                                    && let Some(id) = record["id"].as_str()
                                {
                                    let reply = json!({
                                        "type": "extension_ui_response",
                                        "id": id,
                                        "cancelled": true
                                    });
                                    let _ = write_json_line(&r_stdin, &reply).await;
                                }
                            }
                            Some("response") => {
                                if let Some(id) = record["id"].as_str()
                                    && let Some(waiter) = r_pending.lock().await.remove(id)
                                {
                                    let _ = waiter.send(record);
                                }
                            }
                            _ => {
                                let tx = r_events.lock().await.clone();
                                if let Some(tx) = tx {
                                    let _ = tx.send(record);
                                }
                            }
                        }
                    }
                }
            }
            r_closed.cancel();
            r_pending.lock().await.clear();
            *r_events.lock().await = None;
        });

        let session = Arc::new(Self {
            stdin,
            pending,
            event_tx,
            closed,
            child: Arc::new(Mutex::new(child)),
            applied: Mutex::new(AppliedModel {
                provider: cfg.provider.clone(),
                model: cfg.model.clone(),
                thinking: cfg.thinking_level.clone(),
            }),
            last_fingerprint: Mutex::new(None),
        });

        // Verify Pi RPC initialized cleanly before returning.
        let state = session.send_command(json!({"type": "get_state"}), Duration::from_secs(15)).await
            .context("Pi RPC 启动后未能响应 get_state")?;
        anyhow::ensure!(state["success"] == true, "Pi RPC 状态初始化失败");
        // RPC binds extensions and emits session_start before answering get_state.
        // Pi may otherwise proceed with the shell even if an extension failed to load.
        if guard_rx.try_recv().is_err() {
            session.shutdown().await;
            anyhow::bail!("Pi 未加载 Cutline 的剪辑工具和操作确认，已停止发送。请检查 Pi 版本与工具配置。");
        }
        Ok(session)
    }

    fn is_alive(&self) -> bool {
        !self.closed.is_cancelled()
    }

    async fn send_command(&self, mut cmd: Value, limit: Duration) -> anyhow::Result<Value> {
        anyhow::ensure!(self.is_alive(), "Pi 进程已退出");
        let id = format!("req-{}", Uuid::new_v4());
        cmd.as_object_mut().context("RPC command must be a JSON object")?.insert("id".into(), json!(id));
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id.clone(), tx);
        if let Err(error) = write_json_line(&self.stdin, &cmd).await {
            self.pending.lock().await.remove(&id);
            return Err(error);
        }
        match tokio::time::timeout(limit, rx).await {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(_)) => anyhow::bail!("Pi 进程在响应前退出"),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                anyhow::bail!("等待 Pi 响应超时");
            }
        }
    }

    async fn sync_config(&self, cfg: &PiConfig) -> anyhow::Result<()> {
        let mut applied = self.applied.lock().await;
        if (cfg.provider != applied.provider || cfg.model != applied.model)
            && let (Some(provider), Some(model)) = (&cfg.provider, &cfg.model)
        {
            let resp = self
                .send_command(
                    json!({"type": "set_model", "provider": provider, "modelId": model}),
                    Duration::from_secs(10),
                )
                .await?;
            if resp["success"] != true {
                let err = resp["error"].as_str().unwrap_or("切换模型失败");
                anyhow::bail!("Pi 切换模型失败：{err}");
            }
            applied.provider = Some(provider.clone());
            applied.model = Some(model.clone());
        }
        if cfg.thinking_level != applied.thinking
            && let Some(level) = &cfg.thinking_level
        {
            let resp = self
                .send_command(
                    json!({"type": "set_thinking_level", "level": level}),
                    Duration::from_secs(10),
                )
                .await?;
            if resp["success"] == true {
                applied.thinking = Some(level.clone());
            }
        }
        Ok(())
    }

    async fn abort_gracefully(&self, rx: &mut mpsc::UnboundedReceiver<Value>) -> bool {
        let _ = write_json_line(&self.stdin, &json!({"type": "clear_queue"})).await;
        let _ = write_json_line(&self.stdin, &json!({"type": "abort"})).await;
        let settled = tokio::time::timeout(Duration::from_secs(4), async {
            while let Some(event) = rx.recv().await {
                if event["type"] == "extension_ui_request" {
                    let _ = self.reply_to_approval(&event, false).await;
                }
                if event["type"] == "agent_settled" {
                    return true;
                }
            }
            false
        })
        .await;
        matches!(settled, Ok(true))
    }

    async fn shutdown(&self) {
        self.closed.cancel();
        // Closing stdin requests orderly disposal in Pi RPC mode.
        let _ = self.stdin.lock().await.take();
        let mut child = self.child.lock().await;
        if tokio::time::timeout(Duration::from_secs(2), child.wait()).await.is_err() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }

    async fn reply_to_approval(&self, event: &Value, confirmed: bool) -> anyhow::Result<()> {
        write_json_line(&self.stdin, &json!({
            "type": "extension_ui_response",
            "id": event["id"],
            "confirmed": confirmed,
        })).await
    }

    async fn run_turn(
        &self,
        workspace: &Workspace,
        turn_id: Uuid,
        message: String,
        cfg: &PiConfig,
        cancel: CancellationToken,
    ) -> anyhow::Result<TurnOutcome> {
        self.sync_config(cfg).await?;

        // Subscribe BEFORE sending prompt to avoid missing fast completion.
        let (tx, mut rx) = mpsc::unbounded_channel();
        *self.event_tx.lock().await = Some(tx);

        struct EventCleanup<'a>(&'a Mutex<Option<mpsc::UnboundedSender<Value>>>);
        impl Drop for EventCleanup<'_> {
            fn drop(&mut self) {
                if let Ok(mut guard) = self.0.try_lock() {
                    *guard = None;
                }
            }
        }
        let _cleanup = EventCleanup(&self.event_tx);

        let response = self
            .send_command(json!({"type": "prompt", "message": message}), Duration::from_secs(20))
            .await?;
        if response["success"] != true {
            let err = response["error"].as_str().unwrap_or("Pi 拒绝了本次请求");
            anyhow::bail!("{err}");
        }
        if response["data"]["disposition"].as_str() == Some("handled") {
            return Ok(TurnOutcome::Done);
        }

        let mut active_steps: HashMap<String, ActiveStep> = HashMap::new();
        let mut need_paragraph = false;
        let mut saw_text_in_msg = false;
        let mut last_error: Option<String> = None;

        loop {
            let event = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let clean = self.abort_gracefully(&mut rx).await;
                    return Ok(TurnOutcome::Stopped { clean });
                }
                item = rx.recv() => match item {
                    Some(event) => event,
                    None => anyhow::bail!("Pi 进程在回复完成前意外退出"),
                }
            };

            match event["type"].as_str() {
                Some("extension_ui_request") => {
                    let step = approval_call(&event).and_then(|id| active_steps.get(id));
                    let input = event["message"].as_str().filter(|s| !s.is_empty() && s.len() <= 128 * 1024);
                    let confirmed = if let (Some(step), Some(input)) = (step, input)
                        && matches!(step.tool.as_str(), "bash" | "powershell" | "write" | "edit")
                    {
                        tokio::select! {
                            _ = self.closed.cancelled() => anyhow::bail!("Pi 已退出，本次授权已失效"),
                            allowed = workspace.request_approval(turn_id, &step.tool, input, APPROVAL_TIMEOUT) => allowed,
                        }
                    } else {
                        false
                    };
                    self.reply_to_approval(&event, confirmed && !cancel.is_cancelled()).await?;
                }
                Some("message_start") => {
                    if event["message"]["role"] == "assistant" {
                        saw_text_in_msg = false;
                        need_paragraph = true;
                    }
                }
                Some("message_update") => {
                    let update = &event["assistantMessageEvent"];
                    match update["type"].as_str() {
                        Some("text_start") => {
                            need_paragraph = true;
                        }
                        Some("text_delta") => {
                            if let Some(delta) = update["delta"].as_str().filter(|d| !d.is_empty()) {
                                workspace.append_reply(turn_id, delta, need_paragraph).await;
                                need_paragraph = false;
                                saw_text_in_msg = true;
                            }
                        }
                        Some("error") => {
                            if let Some(msg) = update["error"]["errorMessage"].as_str()
                                .or_else(|| update["error"].as_str())
                            {
                                last_error = Some(msg.to_owned());
                            }
                        }
                        _ => {}
                    }
                }
                Some("message_end") => {
                    let msg = &event["message"];
                    if msg["role"] == "assistant" {
                        if let Some(u) = extract_pi_usage(&msg["usage"]) {
                            workspace.add_usage(turn_id, u).await;
                        }
                        if msg["stopReason"] == "error" {
                            let err = msg["errorMessage"].as_str().unwrap_or("模型生成失败");
                            last_error = Some(err.to_owned());
                        }
                        if !saw_text_in_msg {
                            let fallback = collect_text_blocks(&msg["content"]);
                            if !fallback.is_empty() {
                                workspace.append_reply(turn_id, &fallback, true).await;
                            }
                        }
                    }
                }
                Some("tool_execution_start") => {
                    let call_id = event["toolCallId"].as_str().unwrap_or_default().to_owned();
                    let tool = event["toolName"].as_str().unwrap_or("unknown").to_owned();
                    let (summary, command_label, detail) = format_tool_start(&tool, &event["args"]);
                    let step_id = Uuid::new_v4();
                    active_steps.insert(call_id, ActiveStep { step_id, tool: tool.clone(), command_label });
                    let _ = workspace
                        .start_step(turn_id, ToolStep { id: step_id, tool, status: Status::Running, summary, detail })
                        .await;
                }
                Some("tool_execution_update") => {
                    let call_id = event["toolCallId"].as_str().unwrap_or_default();
                    if let Some(active) = active_steps.get(call_id) {
                        let partial = collect_text_blocks(&event["partialResult"]["content"]);
                        if !partial.is_empty() {
                            let detail = if is_shell_tool(&active.tool) && !active.command_label.is_empty() {
                                format!("$ {}\n{}", active.command_label, tail_chars(&partial, 2400))
                            } else {
                                tail_chars(&partial, 2400)
                            };
                            workspace.update_step_live(turn_id, active.step_id, None, Some(detail)).await;
                        }
                    }
                }
                Some("tool_execution_end") => {
                    let call_id = event["toolCallId"].as_str().unwrap_or_default();
                    if let Some(active) = active_steps.remove(call_id) {
                        let is_error = event["isError"].as_bool().unwrap_or(false);
                        let duration_ms = event["durationMs"].as_u64();
                        let result = &event["result"];
                        let text = collect_text_blocks(&result["content"]);
                        let custom_summary = result["details"]["summary"].as_str().map(str::to_owned);
                        let (summary, detail) = format_tool_end(
                            &active.tool,
                            &active.command_label,
                            custom_summary,
                            &text,
                            is_error,
                            duration_ms,
                        );
                        let status = if is_error { Status::Failed } else { Status::Done };
                        let _ = workspace.finish_step(turn_id, active.step_id, status, summary, detail).await;
                    }
                }
                Some("extension_error") => {
                    let err = event["error"].as_str().unwrap_or("扩展执行异常");
                    eprintln!("Cutline Pi extension error: {err}");
                }
                Some("agent_settled") => {
                    let aborted = event["aborted"].as_bool().unwrap_or(false);
                    if aborted {
                        return Ok(TurnOutcome::Stopped { clean: true });
                    }
                    if let Some(err) = last_error {
                        anyhow::bail!("{err}");
                    }
                    return Ok(TurnOutcome::Done);
                }
                _ => {}
            }
        }
    }
}

fn approval_call(event: &Value) -> Option<&str> {
    event["title"].as_str()?.strip_prefix("cutline:approve:").filter(|id| !id.is_empty())
}

async fn write_json_line(stdin: &Arc<Mutex<Option<ChildStdin>>>, value: &Value) -> anyhow::Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    let mut guard = stdin.lock().await;
    let pipe = guard.as_mut().context("Pi stdin 已关闭")?;
    pipe.write_all(&line).await.context("写入 Pi stdin 失败")?;
    pipe.flush().await.context("刷新 Pi stdin 失败")?;
    Ok(())
}

fn extract_pi_usage(usage: &Value) -> Option<TurnUsage> {
    if !usage.is_object() {
        return None;
    }
    let input = usage["input"]
        .as_u64()
        .or_else(|| usage["input_tokens"].as_u64())
        .or_else(|| usage["promptTokens"].as_u64())
        .unwrap_or(0);
    let output = usage["output"]
        .as_u64()
        .or_else(|| usage["output_tokens"].as_u64())
        .or_else(|| usage["completionTokens"].as_u64())
        .unwrap_or(0);
    let cache_read = usage["cacheRead"]
        .as_u64()
        .or_else(|| usage["cache_read_input_tokens"].as_u64())
        .or_else(|| usage["cache_read_tokens"].as_u64())
        .unwrap_or(0);
    let cache_write = usage["cacheWrite"]
        .as_u64()
        .or_else(|| usage["cache_creation_input_tokens"].as_u64())
        .or_else(|| usage["cache_write_tokens"].as_u64())
        .unwrap_or(0);
    let total = usage["totalTokens"]
        .as_u64()
        .or_else(|| usage["total_tokens"].as_u64())
        .unwrap_or(input + output + cache_read + cache_write);
    let cost_usd = usage["cost"]["total"]
        .as_f64()
        .or_else(|| usage["cost"].as_f64())
        .filter(|c| c.is_finite() && *c > 0.0);
    let u = TurnUsage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        total_tokens: total,
        cost_usd,
    };
    (!u.is_empty()).then_some(u)
}

fn trim_crlf(bytes: &[u8]) -> &[u8] {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    bytes.strip_suffix(b"\r").unwrap_or(bytes)
}

fn collect_text_blocks(content: &Value) -> String {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn one_line(s: &str, max_chars: usize) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = collapsed.chars().take(max_chars).collect();
    if collapsed.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn tail_chars(s: &str, max_chars: usize) -> String {
    let total = s.chars().count();
    if total <= max_chars {
        return s.to_owned();
    }
    let skipped = total - max_chars;
    let tail: String = s.chars().skip(skipped).collect();
    format!("…{tail}")
}

fn is_shell_tool(tool: &str) -> bool {
    matches!(tool, "bash" | "powershell")
}

fn format_tool_start(tool: &str, args: &Value) -> (String, String, Option<String>) {
    match tool {
        "bash" | "powershell" => {
            let cmd = args["command"].as_str().unwrap_or_default().trim();
            let short = one_line(cmd, 80);
            let detail = (!cmd.is_empty()).then(|| format!("$ {}", one_line(cmd, 400)));
            (short, cmd.to_owned(), detail)
        }
        "read" | "write" | "edit" => {
            let path = args["path"].as_str().unwrap_or_default();
            let short = one_line(path, 80);
            (short.clone(), short, None)
        }
        "grep" | "find" | "ls" => {
            let label = args["pattern"]
                .as_str()
                .or_else(|| args["path"].as_str())
                .unwrap_or_default();
            let short = one_line(label, 80);
            (short.clone(), short, None)
        }
        _ => (String::new(), String::new(), None),
    }
}

fn format_tool_end(
    tool: &str,
    command_label: &str,
    custom_summary: Option<String>,
    text: &str,
    is_error: bool,
    duration_ms: Option<u64>,
) -> (String, Option<String>) {
    if let Some(summary) = custom_summary {
        let detail = (is_error && !text.trim().is_empty()).then(|| tail_chars(text.trim(), 1500));
        return (summary, detail);
    }
    let dur = duration_ms
        .filter(|&ms| ms >= 500)
        .map(|ms| format!(" · {:.1}s", ms as f64 / 1000.0))
        .unwrap_or_default();
    match tool {
        "bash" | "powershell" => {
            let short_cmd = one_line(command_label, 70);
            let summary = if is_error {
                format!("失败：{short_cmd}{dur}")
            } else {
                format!("{short_cmd}{dur}")
            };
            let trimmed = text.trim();
            let detail = if trimmed.is_empty() {
                (!command_label.is_empty()).then(|| format!("$ {}", one_line(command_label, 400)))
            } else {
                Some(format!("$ {}\n{}", one_line(command_label, 400), tail_chars(trimmed, 3000)))
            };
            (summary, detail)
        }
        "read" | "write" | "edit" | "grep" | "find" | "ls" => {
            let summary = if is_error {
                one_line(text.trim(), 90)
            } else if !command_label.is_empty() {
                format!("{command_label}{dur}")
            } else {
                format!("完成{dur}")
            };
            let detail = (is_error && !text.trim().is_empty()).then(|| tail_chars(text.trim(), 1500));
            (summary, detail)
        }
        _ => {
            let summary = if is_error {
                one_line(text.trim(), 90)
            } else {
                format!("完成{dur}")
            };
            let detail = (!text.trim().is_empty()).then(|| tail_chars(text.trim(), 1500));
            (summary, detail)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonl_framing_preserves_unicode_line_separators() {
        let line = "{\"type\":\"text\",\"delta\":\"a\u{2028}b\u{2029}c\"}\r\n".as_bytes();
        let trimmed = trim_crlf(line);
        let parsed: Value = serde_json::from_slice(trimmed).unwrap();
        assert_eq!(parsed["delta"], "a\u{2028}b\u{2029}c");
    }

    #[test]
    fn tail_truncation_handles_multibyte_chinese() {
        let s = "这是一段很长的中文输出内容测试";
        assert_eq!(tail_chars(s, 4), "…内容测试");
        assert_eq!(tail_chars(s, 100), s);
    }
}
