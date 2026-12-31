use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    future::Future,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Context;
use serde::Serialize;
use tokio::{
    sync::{Mutex, OwnedMutexGuard, oneshot, watch},
    time::{Instant as TokioInstant, timeout_at},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

tokio::task_local! {
    /// Pointer identity of the Workspace whose held turn writer may be reused
    /// by the T07 commit transaction in this task. Installed only through
    /// [`scope_with_turn_writer`] with a live [`TurnWriterGuard`].
    static HELD_TURN_WRITER: usize;
}

use crate::{
    application::speech::protection,
    project::{
        Asset, PreviewError, PreviewState, PreviewStatus, Project, Revision, Status, ToolApproval, ToolStep, Turn,
        TurnUsage,
    },
};

#[derive(Serialize)]
pub struct ProjectEntry {
    id: Uuid,
    name: String,
    created_at: u64,
    cover_asset: Option<Uuid>,
    cover_id: Option<Uuid>,
    asset_count: usize,
    version_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_dir: Option<PathBuf>,
}

pub const STORE_LOCKED_CONTEXT: &str = "此工作区已由另一个 Cutline 进程打开";

struct StoreLock(File);

impl Drop for StoreLock {
    fn drop(&mut self) {
        // A concurrently spawned process may briefly inherit the same open
        // file description until exec. Reopening the store must not wait for it.
        let _ = self.0.unlock();
    }
}

pub struct Store {
    data_dir: PathBuf,
    root: PathBuf,
    projects: Mutex<BTreeMap<Uuid, Arc<Workspace>>>,
    desktop_drop: std::sync::Mutex<Option<DesktopDrop>>,
    _lock: StoreLock,
}

struct DesktopDrop {
    token: Uuid,
    created: Instant,
    paths: Vec<PathBuf>,
}

impl Store {
    /// Only the native shell supplies paths. The webview can claim the most
    /// recent drop once, without providing paths or acquiring filesystem access.
    pub fn stage_desktop_drop(&self, paths: &[PathBuf]) -> Uuid {
        let token = Uuid::new_v4();
        *self.desktop_drop.lock().unwrap() = Some(DesktopDrop {
            token,
            created: Instant::now(),
            paths: paths.to_vec(),
        });
        token
    }

    pub(crate) fn take_desktop_drop(&self, token: Uuid) -> Option<Vec<PathBuf>> {
        let mut pending = self.desktop_drop.lock().unwrap();
        if pending.as_ref()?.token != token {
            return None;
        }
        let drop = pending.take()?;
        (drop.created.elapsed() < Duration::from_secs(30)).then_some(drop.paths)
    }

    /// Open a store with the existing warning, lock and recovery behavior.
    pub fn open(dir: &Path) -> anyhow::Result<Self> {
        Self::open_inner(dir, true)
    }

    /// Open a store without writing sibling-project warnings to stderr.
    ///
    /// Used by standalone CLI commands whose stdout/stderr contract forbids log
    /// lines. `.lock` acquisition, lock error text, interrupted-running-turn
    /// recovery and skipping of unreadable/corrupt/ID-mismatch projects are
    /// identical to [`Store::open`]; only the warning `eprintln!` calls are
    /// suppressed.
    pub fn open_quiet(dir: &Path) -> anyhow::Result<Self> {
        Self::open_inner(dir, false)
    }

    fn open_inner(dir: &Path, warnings: bool) -> anyhow::Result<Self> {
        fs::create_dir_all(dir)?;
        let dir = dir.canonicalize()?;
        let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(dir.join(".lock"))?;
        lock.try_lock().context(STORE_LOCKED_CONTEXT)?;
        let lock = StoreLock(lock);
        let root = dir.join("projects");
        fs::create_dir_all(&root)?;
        let mut projects = BTreeMap::new();
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            let Ok(id) = entry.file_name().to_string_lossy().parse::<Uuid>() else { continue };
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let dir = entry.path();
            let manifest = dir.join("project.json");
            if !manifest.is_file() {
                continue;
            }
            let bytes = match fs::read(&manifest) {
                Ok(bytes) => bytes,
                Err(error) => {
                    if warnings {
                        eprintln!("Cutline: 跳过无法读取的工作区 {id}: {error}");
                    }
                    continue;
                }
            };
            let mut project: Project = match serde_json::from_slice(&bytes) {
                Ok(project) => project,
                Err(error) => {
                    if warnings {
                        eprintln!("Cutline: 跳过已损坏的工作区 {id}: {error}");
                    }
                    continue;
                }
            };
            if project.id != id {
                if warnings {
                    eprintln!("Cutline: 跳过 ID 不一致的工作区 {id}");
                }
                continue;
            }
            // Older Windows builds persisted canonical drive paths without
            // their verbatim prefix. Restore only that prefix in memory; never
            // follow a redirected folder or rewrite a manifest on open.
            #[cfg(windows)]
            if let Some(path) = &mut project.workspace_dir
                && path.is_absolute()
                && let Some(std::path::Component::Prefix(prefix)) = path.components().next()
                && matches!(prefix.kind(), std::path::Prefix::Disk(_))
            {
                let mut verbatim = std::ffi::OsString::from(r"\\?\");
                verbatim.push(path.as_os_str());
                *path = PathBuf::from(verbatim);
            }
            if let Some(turn) = project.turns.last_mut().filter(|turn| turn.status == Status::Running) {
                turn.finish(Status::Stopped, Some("上次运行已中断，可以继续发送消息。".into()));
                persist(&dir, &project)?;
            }
            projects.insert(id, Arc::new(Workspace::new(dir, project)));
        }
        Ok(Self { data_dir: dir, root, projects: Mutex::new(projects), desktop_drop: Default::default(), _lock: lock })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub async fn list(&self) -> Vec<ProjectEntry> {
        let projects = self.projects.lock().await;
        let mut entries = Vec::with_capacity(projects.len());
        for workspace in projects.values() {
            let project = &workspace.state.lock().await.project;
            entries.push(ProjectEntry {
                id: project.id, name: project.name.clone(), created_at: project.created_at,
                cover_asset: project.assets.first().map(|asset| asset.id),
                cover_id: project.covers.last().map(|cover| cover.id),
                asset_count: project.assets.len() + project.artwork.len() + project.sounds.len(),
                version_count: project.revisions.len(),
                workspace_dir: project.workspace_dir.clone(),
            });
        }
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.created_at));
        entries
    }

    pub async fn get(&self, id: Uuid) -> Option<Arc<Workspace>> {
        self.projects.lock().await.get(&id).cloned()
    }

    pub async fn find_by_workspace_dir(&self, dir: &Path) -> Option<Arc<Workspace>> {
        let projects = self.projects.lock().await;
        for ws in projects.values() {
            let p = &ws.state.lock().await.project;
            if p.workspace_dir.as_deref() == Some(dir) {
                return Some(ws.clone());
            }
        }
        None
    }

    pub async fn create(&self, name: String) -> anyhow::Result<Project> {
        let mut projects = self.projects.lock().await;
        let dir = tempfile::Builder::new().prefix(".project-").tempdir_in(&self.root)?;
        let id = Uuid::new_v4();
        let name = if name.is_empty() { format!("剪辑 {:02}", projects.len() + 1) } else { name };
        let project = Project {
            id, name, created_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis().try_into()?,
            rate: None, assets: Vec::new(), revisions: Vec::new(), current: None,
            previews: Default::default(), preview_tasks: Default::default(), timings: Default::default(),
            turns: Vec::new(),
            artwork: Vec::new(), covers: Vec::new(), sounds: Vec::new(),
            workspace_dir: None, workspace_files: Vec::new(), workspace_issues: Vec::new(),
        };
        fs::create_dir(dir.path().join("media"))?;
        fs::create_dir(dir.path().join("revisions"))?;
        fs::create_dir(dir.path().join("work"))?;
        persist(dir.path(), &project)?;
        let destination = self.root.join(id.to_string());
        fs::rename(dir.path(), &destination)?;
        let _ = dir.keep();
        projects.insert(id, Arc::new(Workspace::new(destination, project.clone())));
        Ok(project)
    }
}

struct State {
    project: Project,
    generation: u64,
    cancel: Option<CancellationToken>,
    approval: Option<PendingApproval>,
}

struct PendingApproval {
    request: ToolApproval,
    deadline: TokioInstant,
    reply: oneshot::Sender<bool>,
}

impl State {
    fn live_approval(&self) -> Option<ToolApproval> {
        self.approval.as_ref().map(|pending| pending.request.clone())
    }

    fn live_project(&self) -> Project {
        let mut project = self.project.clone();
        if let Some(turn) = project.turns.last_mut() {
            turn.approval = self.live_approval();
        }
        project
    }
}

/// Proof token for a workspace writer held for the whole lifetime of one Pi
/// turn. The guard is not reentrant and cannot be cloned; dropping it releases
/// the writer only after every task-local reuse scope and turn reference ends.
pub(crate) struct TurnWriterGuard {
    _guard: OwnedMutexGuard<()>,
    workspace_id: usize,
}

/// Run `future` with permission to reuse the live writer held by `guard` in
/// [`crate::session::commit_revision`]. The task-local value carries the exact
/// Workspace pointer identity; a task, another Workspace, or a task without a
/// live `TurnWriterGuard` reference still takes the normal writer lock and
/// observes `WriterBusy`.
pub(crate) async fn scope_with_turn_writer<F>(
    guard: &TurnWriterGuard,
    future: F,
) -> F::Output
where
    F: Future,
{
    HELD_TURN_WRITER.scope(guard.workspace_id, future).await
}

/// True only inside [`scope_with_turn_writer`] for this exact Workspace.
pub(crate) fn workspace_writer_reused(workspace: &Workspace) -> bool {
    HELD_TURN_WRITER
        .try_with(|workspace_id| *workspace_id == workspace as *const Workspace as usize)
        .unwrap_or(false)
}

pub struct Workspace {
    pub dir: PathBuf,
    pub preview_lock: Mutex<()>,
    state: Mutex<State>,
    writer: Arc<Mutex<()>>,
    session_token: String,
    notify: watch::Sender<u64>,
}

impl Workspace {
    fn new(dir: PathBuf, project: Project) -> Self {
        let (notify, _) = watch::channel(0u64);
        Self {
            dir,
            preview_lock: Mutex::new(()),
            state: Mutex::new(State { project, generation: 0, cancel: None, approval: None }),
            writer: Arc::new(Mutex::new(())),
            session_token: Uuid::new_v4().to_string(),
            notify,
        }
    }

    fn bump(&self) {
        self.notify.send_modify(|seq| *seq = seq.wrapping_add(1));
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.notify.subscribe()
    }

    pub fn session_token(&self) -> &str {
        &self.session_token
    }

    pub async fn active_turn_for_token(&self, token: &str) -> Option<(Uuid, CancellationToken)> {
        if token != self.session_token {
            return None;
        }
        let state = self.state.lock().await;
        let turn = state.project.turns.last().filter(|t| t.status == Status::Running && t.model.is_some())?;
        let cancel = state.cancel.clone()?;
        Some((turn.id, cancel))
    }

    pub fn work_dir(&self) -> PathBuf {
        self.dir.join("work")
    }

    pub fn pi_sessions_dir(&self) -> PathBuf {
        self.dir.join("pi-sessions")
    }

    pub fn acquire(&self) -> anyhow::Result<OwnedMutexGuard<()>> {
        self.writer.clone().try_lock_owned().context("当前项目正在处理素材或执行剪辑")
    }

    /// Acquire the unique workspace writer for an active embedded Pi turn and
    /// keep it held until the returned proof token is dropped. This is the only
    /// way to obtain a writer that T07 may reuse via [`scope_with_turn_writer`].
    pub(crate) fn acquire_turn_writer(&self) -> anyhow::Result<TurnWriterGuard> {
        Ok(TurnWriterGuard {
            _guard: self.acquire()?,
            workspace_id: self as *const Self as usize,
        })
    }

    /// Select small pieces of state without cloning every revision and reply.
    pub async fn read<T>(&self, f: impl FnOnce(&Project) -> T) -> T {
        f(&self.state.lock().await.project)
    }

    /// Live text, tool detail and usage only mutate the last turn. Every committed
    /// project change increments generation and forces the next event to resync.
    pub async fn stream_event(&self, previous: Option<u64>) -> serde_json::Result<(u64, String)> {
        let state = self.state.lock().await;
        let generation = state.generation;
        if previous == Some(generation) && let Some(mut turn) = state.project.turns.last().cloned() {
            turn.approval = state.live_approval();
            drop(state);
            return Ok((generation, format!("event: turn\ndata: {}\n\n", serde_json::to_string(&turn)?)));
        }
        let project = state.live_project();
        drop(state);
        Ok((generation, format!("data: {}\n\n", serde_json::to_string(&project)?)))
    }

    pub async fn snapshot(&self) -> Project {
        self.state.lock().await.project.clone()
    }

    pub(crate) async fn live_snapshot(&self) -> Project {
        self.state.lock().await.live_project()
    }

    /// The prompt and reply channel live outside project.json and model context.
    /// A successful decision consumes the channel, including across multiple tabs.
    pub(crate) async fn request_approval(
        &self, turn: Uuid, tool: &str, input: &str, limit: Duration,
    ) -> bool {
        let mut state = self.state.lock().await;
        let Some(cancel) = state.cancel.clone() else { return false };
        if cancel.is_cancelled() || state.approval.is_some() || !state.project.turns.last()
            .is_some_and(|t| t.id == turn && t.status == Status::Running && t.model.is_some())
        {
            return false;
        }
        let id = Uuid::new_v4();
        let (reply, rx) = oneshot::channel();
        let deadline = TokioInstant::now() + limit;
        state.approval = Some(PendingApproval {
            request: ToolApproval {
                id, tool: tool.into(), input: input.into(), cwd: self.work_dir().display().to_string(),
            },
            deadline,
            reply,
        });
        drop(state);
        self.bump();
        let approved = tokio::select! {
            biased;
            _ = cancel.cancelled() => false,
            answer = timeout_at(deadline, rx) => matches!(answer, Ok(Ok(true))),
        };
        if !approved {
            self.answer_approval(turn, id, false).await;
        }
        approved && !cancel.is_cancelled()
    }

    pub(crate) async fn answer_approval(&self, turn: Uuid, id: Uuid, allow: bool) -> bool {
        let mut state = self.state.lock().await;
        if !state.project.turns.last().is_some_and(|t| t.id == turn && t.status == Status::Running)
            || !state.approval.as_ref().is_some_and(|pending| pending.request.id == id)
        {
            return false;
        }
        let pending = state.approval.take().unwrap();
        // A late HTTP response can win the scheduling race with the timeout task.
        let active = TokioInstant::now() < pending.deadline
            && state.cancel.as_ref().is_some_and(|cancel| !cancel.is_cancelled());
        drop(state);
        self.bump();
        pending.reply.send(allow && active).is_ok() && active
    }

    pub fn source_path(&self, asset: &Asset) -> PathBuf {
        if let Some(ext_path) = &asset.external_path
            && ext_path.is_file()
        {
            return ext_path.clone();
        }
        self.dir.join("media").join(format!("{}.{}", asset.id, asset.extension))
    }

    pub fn poster_path(&self, id: Uuid) -> PathBuf {
        self.dir.join("media").join(format!("{id}.jpg"))
    }

    pub fn asset_transcript_path(&self, id: Uuid) -> PathBuf {
        self.dir.join("media").join(format!("{id}.transcript.json"))
    }

    pub fn revision_dir(&self, id: Uuid) -> PathBuf {
        self.dir.join("revisions").join(id.to_string())
    }

    pub fn revision_transcript_path(&self, id: Uuid) -> PathBuf {
        self.revision_dir(id).join("transcript.json")
    }

    pub fn sound_path(&self, id: Uuid) -> PathBuf {
        self.dir.join("sounds").join(format!("{id}.flac"))
    }

    pub async fn update<T>(&self, change: impl FnOnce(&mut Project) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let mut state = self.state.lock().await;
        let mut next = state.project.clone();
        let result = change(&mut next)?;
        persist(&self.dir, &next)?;
        state.project = next;
        state.generation = state.generation.wrapping_add(1);
        drop(state);
        self.bump();
        Ok(result)
    }

    pub async fn begin(&self, turn: Turn, cancel: CancellationToken) -> anyhow::Result<Project> {
        let mut state = self.state.lock().await;
        let mut next = state.project.clone();
        next.turns.push(turn);
        persist(&self.dir, &next)?;
        state.project = next;
        state.generation = state.generation.wrapping_add(1);
        state.cancel = Some(cancel);
        state.approval = None;
        let project = state.project.clone();
        drop(state);
        self.bump();
        Ok(project)
    }

    pub async fn cancel(&self, id: Uuid) -> bool {
        let state = self.state.lock().await;
        if state.project.turns.last().is_some_and(|turn| turn.id == id && turn.status == Status::Running)
            && let Some(cancel) = &state.cancel
        {
            cancel.cancel();
            return true;
        }
        false
    }

    pub async fn append_reply(&self, id: Uuid, text: &str, paragraph: bool) {
        let mut state = self.state.lock().await;
        if let Ok(turn) = state.project.turn_mut(id) {
            if paragraph && !turn.reply.is_empty() {
                turn.reply.push_str("\n\n");
            }
            turn.reply.push_str(text);
            drop(state);
            self.bump();
        }
    }

    pub async fn add_usage(&self, id: Uuid, delta: TurnUsage) {
        if delta.is_empty() {
            return;
        }
        let mut state = self.state.lock().await;
        if let Ok(turn) = state.project.turn_mut(id) {
            turn.usage.get_or_insert_with(TurnUsage::default).add(&delta);
            drop(state);
            self.bump();
        }
    }

    pub async fn start_step(&self, turn_id: Uuid, step: ToolStep) -> anyhow::Result<()> {
        self.update(|project| {
            project.turn_mut(turn_id)?.steps.push(step);
            Ok(())
        }).await
    }

    pub async fn update_step_live(&self, turn_id: Uuid, step_id: Uuid, summary: Option<String>, detail: Option<String>) {
        let mut state = self.state.lock().await;
        if let Ok(turn) = state.project.turn_mut(turn_id)
            && let Some(step) = turn.steps.iter_mut().find(|s| s.id == step_id)
        {
            if let Some(summary) = summary {
                step.summary = summary;
            }
            if detail.is_some() {
                step.detail = detail;
            }
            drop(state);
            self.bump();
        }
    }

    pub async fn finish_step(
        &self,
        turn_id: Uuid,
        step_id: Uuid,
        status: Status,
        summary: String,
        detail: Option<String>,
    ) -> anyhow::Result<()> {
        self.update(|project| {
            let step = project.turn_mut(turn_id)?.steps.iter_mut().find(|s| s.id == step_id)
                .context("工具记录已切换")?;
            step.status = status;
            step.summary = summary;
            if detail.is_some() {
                step.detail = detail;
            }
            Ok(())
        }).await
    }

    pub async fn finish(&self, id: Uuid, status: Status, notice: Option<String>) {
        let mut state = self.state.lock().await;
        if let Ok(turn) = state.project.turn_mut(id) {
            turn.finish(status, notice);
        }
        state.cancel = None;
        state.approval = None;
        state.generation = state.generation.wrapping_add(1);
        if let Err(error) = persist(&self.dir, &state.project) {
            eprintln!("Could not save the end of turn {id}: {error:#}");
            if let Ok(turn) = state.project.turn_mut(id) {
                turn.notice = Some("消息未能写入本机存储。".into());
            }
        }
        drop(state);
        self.bump();
    }

    /// Read one revision's preview lifecycle status. Legacy projects without an
    /// explicit record report `Playable` when `preview.mp4` exists, else `Saved`.
    pub async fn preview_status(&self, revision_id: Uuid) -> anyhow::Result<PreviewStatus> {
        let preview_exists = self.revision_dir(revision_id).join("preview.mp4").is_file();
        self.read(|project| project.preview_status(revision_id, preview_exists)).await
    }

    pub async fn set_preview_status(&self, revision_id: Uuid, status: PreviewStatus) -> anyhow::Result<()> {
        anyhow::ensure!(self.revision_dir(revision_id).join("preview.mp4").is_file() || status.state != PreviewState::Playable,
            "预览文件不存在，不能标记为可播放");
        self.update(|project| project.set_preview_status(revision_id, status)).await
    }

    pub async fn set_preview_state(&self, revision_id: Uuid, state: PreviewState) -> anyhow::Result<()> {
        let status = match state {
            PreviewState::Saved => PreviewStatus::saved(),
            PreviewState::Pending => PreviewStatus::pending(),
            PreviewState::Generating => PreviewStatus::generating(),
            PreviewState::Playable => PreviewStatus::playable(),
            PreviewState::Failed => PreviewStatus::failed(PreviewError::new("preview_failed", "预览生成失败")),
        };
        self.set_preview_status(revision_id, status).await
    }

    /// Record a failed preview without changing revisions, current or turns.
    pub async fn mark_preview_failed(&self, revision_id: Uuid, error: PreviewError) -> anyhow::Result<()> {
        self.update(|project| project.mark_preview_failed(revision_id, error)).await
    }

    /// Persist a revision and make it current without requiring a rendered
    /// `preview.mp4`. The revision starts in the `Saved` preview state.
    pub async fn save_revision_only(&self, revision: Revision) -> anyhow::Result<()> {
        let revision_id = revision.id;
        let started = Instant::now();
        let mut protection_rollback = None;
        let result = self.update(|project| {
            anyhow::ensure!(project.current == revision.parent, "版本已变化");
            project.validate_new_revision(&revision)?;
            let prepared = protection::prepare_child_sync(&self.dir, project, &revision)
                .map_err(|error| anyhow::anyhow!("保护区域校验失败：{error}"))?;
            if let Some(prepared) = prepared.as_ref() {
                let rollback = protection::commit_prepared_sync(&self.dir, prepared)
                    .map_err(|error| anyhow::anyhow!("保护记录写入失败：{error}"))?;
                protection_rollback = Some(rollback);
            }
            project.turn_mut(revision.turn_id)?.revision = Some(revision.id);
            project.current = Some(revision_id);
            project.revisions.push(revision);
            project.previews.insert(revision_id, PreviewStatus::saved());
            Ok(())
        }).await;
        if let Err(error) = result {
            if let Some(rollback) = protection_rollback.as_ref() {
                let _ = protection::rollback_prepared_sync(&self.dir, rollback);
            }
            return Err(error);
        }
        let elapsed_ms = elapsed_ms(started);
        if let Err(error) = self.update(|project| project.set_commit_elapsed_ms(revision_id, elapsed_ms)).await {
            eprintln!("Cutline: 未能记录版本提交耗时: {error:#}");
        }
        Ok(())
    }

    /// Publish a fully staged preview and atomically switch `current` to it.
    pub async fn publish(&self, revision: Revision, staged: tempfile::TempDir) -> anyhow::Result<()> {
        let destination = self.revision_dir(revision.id);
        let revision_id = revision.id;
        let mut installed = false;
        let mut protection_rollback = None;
        let started = Instant::now();
        let result = self.update(|project| {
            anyhow::ensure!(project.current == revision.parent, "版本已变化");
            project.validate_new_revision(&revision)?;
            let prepared = protection::prepare_child_sync(&self.dir, project, &revision)
                .map_err(|error| anyhow::anyhow!("保护区域校验失败：{error}"))?;
            if let Some(prepared) = prepared.as_ref() {
                let rollback = protection::commit_prepared_sync(&self.dir, prepared)
                    .map_err(|error| anyhow::anyhow!("保护记录写入失败：{error}"))?;
                protection_rollback = Some(rollback);
            }
            project.turn_mut(revision.turn_id)?.revision = Some(revision_id);
            fs::rename(staged.path(), &destination).context("无法保存剪辑文件")?;
            installed = true;
            project.current = Some(revision_id);
            project.revisions.push(revision);
            project.previews.insert(revision_id, PreviewStatus::playable());
            Ok(())
        }).await.inspect_err(|_| {
            if installed {
                let _ = fs::remove_dir_all(&destination);
            }
        });
        if let Err(error) = result {
            if let Some(rollback) = protection_rollback.as_ref() {
                let _ = protection::rollback_prepared_sync(&self.dir, rollback);
            }
            if installed {
                let _ = fs::remove_dir_all(&destination);
            }
            return Err(error);
        }
        if installed {
            let _ = staged.keep();
        }
        let elapsed_ms = elapsed_ms(started);
        if let Err(error) = self.update(|project| project.set_commit_elapsed_ms(revision_id, elapsed_ms)).await {
            eprintln!("Cutline: 未能记录版本提交耗时: {error:#}");
        }
        Ok(())
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn persist(dir: &Path, project: &Project) -> anyhow::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(file.as_file_mut(), project)?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist(dir.join("project.json"))?;
    Ok(())
}

#[cfg(test)]
mod store_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn closing_store_releases_lock_even_with_duplicate_descriptor() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path()).unwrap();
        let duplicate = store._lock.0.try_clone().unwrap();
        assert!(Store::open(temp.path()).is_err());
        drop(store);
        let reopened = Store::open(temp.path()).unwrap();
        drop(duplicate);
        assert!(Store::open(temp.path()).is_err());
        drop(reopened);
    }

    #[test]
    fn expired_desktop_drop_cannot_be_claimed() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path()).unwrap();
        let paths = [temp.path().join("片段.mp4")];
        let expired = store.stage_desktop_drop(&paths);
        store.desktop_drop.lock().unwrap().as_mut().unwrap().created -= Duration::from_secs(30);
        assert!(store.take_desktop_drop(expired).is_none());
        let fresh = store.stage_desktop_drop(&paths);
        assert_eq!(store.take_desktop_drop(fresh).unwrap(), paths);
    }
}

#[cfg(test)]
mod approval_tests {
    use super::*;
    use serde_json::Value;

    const INPUT: &str = r#"{"path":"notes.txt","content":"only-in-live-snapshot"}"#;

    async fn begin(store: &Store) -> (Arc<Workspace>, Uuid) {
        let project = store.create("approval".into()).await.unwrap();
        let ws = store.get(project.id).await.unwrap();
        let turn = Turn::new("写入".into(), None, Some("pi".into()));
        let id = turn.id;
        ws.begin(turn, CancellationToken::new()).await.unwrap();
        (ws, id)
    }

    async fn pending(ws: &Arc<Workspace>, id: Uuid) -> (Uuid, tokio::task::JoinHandle<bool>) {
        let mut changes = ws.subscribe();
        let worker = ws.clone();
        let result = tokio::spawn(async move {
            worker.request_approval(id, "write", INPUT, Duration::from_secs(30)).await
        });
        tokio::time::timeout(Duration::from_secs(2), changes.changed()).await.unwrap().unwrap();
        let live = ws.live_snapshot().await;
        let request = live.turns.last().unwrap().approval.as_ref().unwrap();
        assert_eq!(request.input, INPUT);
        (request.id, result)
    }

    #[tokio::test]
    async fn approvals_are_live_only_and_consumed_once_per_request() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(&temp.path().join("data")).unwrap();
        let (ws, turn) = begin(&store).await;
        let (other, other_turn) = begin(&store).await;
        let (id, result) = pending(&ws, turn).await;
        let (generation, full) = ws.stream_event(None).await.unwrap();
        let (_, delta) = ws.stream_event(Some(generation)).await.unwrap();
        let data = |event: &str| -> Value {
            serde_json::from_str(event.split_once("data: ").unwrap().1).unwrap()
        };
        assert!(delta.starts_with("event: turn\n"));
        assert_eq!(data(&full)["turns"][0], data(&delta));
        assert_eq!(data(&delta)["approval"]["id"], id.to_string());
        assert!(ws.snapshot().await.turns[0].approval.is_none());
        let restored: Turn = serde_json::from_value(data(&delta)).unwrap();
        assert!(restored.approval.is_none());
        ws.update(|_| Ok(())).await.unwrap();
        let saved = fs::read_to_string(ws.dir.join("project.json")).unwrap();
        assert!(!saved.contains(&id.to_string()) && !saved.contains("only-in-live-snapshot"));

        assert!(!other.answer_approval(other_turn, id, true).await);
        assert!(!ws.answer_approval(other_turn, id, true).await);
        assert!(!ws.answer_approval(turn, Uuid::new_v4(), true).await);
        assert!(!ws.request_approval(turn, "edit", INPUT, Duration::ZERO).await);
        let changes = ws.subscribe();
        assert!(ws.answer_approval(turn, id, true).await);
        assert!(changes.has_changed().unwrap());
        assert!(!ws.answer_approval(turn, id, true).await);
        assert!(result.await.unwrap());
        assert!(ws.live_snapshot().await.turns[0].approval.is_none());
        let (second, result) = pending(&ws, turn).await;
        assert!(!ws.answer_approval(turn, id, true).await);
        assert!(ws.answer_approval(turn, second, false).await);
        assert!(!result.await.unwrap());
    }

    #[tokio::test]
    async fn timeout_cancellation_and_turn_end_invalidate_approvals() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(&temp.path().join("data")).unwrap();
        let (ws, turn) = begin(&store).await;
        assert!(!ws.request_approval(turn, "write", INPUT, Duration::ZERO).await);
        assert!(ws.live_snapshot().await.turns[0].approval.is_none());
        let (expired, result) = pending(&ws, turn).await;
        ws.state.lock().await.approval.as_mut().unwrap().deadline = TokioInstant::now();
        assert!(!ws.answer_approval(turn, expired, true).await);
        assert!(!result.await.unwrap());

        let (stopped, result) = pending(&ws, turn).await;
        assert!(ws.cancel(turn).await);
        assert!(!ws.answer_approval(turn, stopped, true).await);
        assert!(!result.await.unwrap());
        ws.finish(turn, Status::Stopped, None).await;
        let next = Turn::new("再试".into(), None, Some("pi".into()));
        let next_id = next.id;
        ws.begin(next, CancellationToken::new()).await.unwrap();
        let (current, result) = pending(&ws, next_id).await;
        assert!(!ws.answer_approval(next_id, stopped, true).await);
        assert!(!ws.answer_approval(turn, current, true).await);
        ws.finish(next_id, Status::Failed, None).await;
        assert!(!result.await.unwrap());
        assert!(!ws.answer_approval(next_id, current, true).await);
        assert!(ws.live_snapshot().await.turns.iter().all(|turn| turn.approval.is_none()));
    }
}

#[cfg(test)]
mod turn_writer_reuse_tests {
    use super::*;

    #[tokio::test]
    async fn scoped_turn_writer_reuse_is_exact_workspace_and_scope_only() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = Store::open(&temp.path().join("data")).expect("store");
        let first = store.create("first".into()).await.expect("first");
        let second = store.create("second".into()).await.expect("second");
        let ws1 = store.get(first.id).await.expect("ws1");
        let ws2 = store.get(second.id).await.expect("ws2");

        let guard = ws1.acquire_turn_writer().expect("hold turn writer");
        assert!(!workspace_writer_reused(&ws1), "outside scope no reuse");
        assert!(ws1.acquire().is_err(), "held writer blocks other tasks");
        scope_with_turn_writer(&guard, async {
            assert!(workspace_writer_reused(&ws1));
            assert!(!workspace_writer_reused(&ws2), "pointer identity prevents other workspace reuse");
            assert!(ws1.acquire().is_err(), "reuse scope never releases the unique guard");
            assert!(ws2.acquire().is_ok(), "other workspace still acquires normally");
            let ws1_for_task = ws1.clone();
            let spawned = tokio::spawn(async move { workspace_writer_reused(&ws1_for_task) }).await.expect("spawn");
            assert!(!spawned, "task-local scope does not leak into unrelated spawned tasks");
        })
        .await;
        assert!(!workspace_writer_reused(&ws1));
        drop(guard);
        assert!(ws1.acquire().is_ok(), "drop releases the turn writer");
    }
}
