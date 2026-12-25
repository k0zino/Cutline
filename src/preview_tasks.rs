//! Version-bound preview tasks and separate commit/preview timing (T08-B).
//!
//! This module is transport- and Pi-independent. It does not invoke FFmpeg or
//! any renderer: callers submit work for a specific revision and either install
//! a staged preview result through `complete` or record a structured failure.
//! The default synchronous `agent::render` path is intentionally unchanged.

use std::{
    any::Any,
    fs, io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context as TaskContext, Poll},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    project::{PreviewError, PreviewStatus, Project, Revision},
    store::Workspace,
};

/// Injectable millisecond clock for deterministic task and timing tests.
pub trait TaskClock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// Wall-clock implementation used by default.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl TaskClock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
            .unwrap_or(0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewTaskState {
    Pending,
    Generating,
    Playable,
    Failed,
}

impl PreviewTaskState {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Pending | Self::Generating)
    }
}

/// One preview generation bound to an immutable revision id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewTask {
    pub task_id: Uuid,
    pub revision_id: Uuid,
    pub generation: u64,
    pub state: PreviewTaskState,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<PreviewError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_elapsed_ms: Option<u64>,
}

impl PreviewTask {
    pub fn handle(&self) -> PreviewTaskHandle {
        PreviewTaskHandle {
            revision_id: self.revision_id,
            task_id: self.task_id,
            generation: self.generation,
        }
    }
}

/// Identity carried by callers to start/finish/retry a specific task generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewTaskHandle {
    pub revision_id: Uuid,
    pub task_id: Uuid,
    pub generation: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionTiming {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_elapsed_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewTaskOutcome {
    Applied,
    Stale,
}

/// Coordinates persisted preview tasks against a `Workspace`.
///
/// All state changes are serialized through `Workspace::update` and persisted
/// with `project.json`. Late results for a replaced task generation or another
/// revision are rejected without touching files, `current`, or other versions.
pub struct PreviewTaskCoordinator {
    workspace: Arc<Workspace>,
    clock: Arc<dyn TaskClock>,
}

impl PreviewTaskCoordinator {
    pub fn new(workspace: Arc<Workspace>) -> Self {
        Self::with_clock(workspace, Arc::new(SystemClock))
    }

    pub fn with_clock(workspace: Arc<Workspace>, clock: Arc<dyn TaskClock>) -> Self {
        Self { workspace, clock }
    }

    pub fn workspace(&self) -> &Arc<Workspace> {
        &self.workspace
    }

    /// Latest task record for a revision, if any.
    pub async fn task(&self, revision_id: Uuid) -> Option<PreviewTask> {
        self.workspace
            .read(|project| project.preview_tasks.get(&revision_id).cloned())
            .await
    }

    /// Separate commit/preview timing record for a revision, if any.
    pub async fn timing(&self, revision_id: Uuid) -> Option<RevisionTiming> {
        self.workspace
            .read(|project| project.timings.get(&revision_id).cloned())
            .await
    }

    /// Save a revision without generating preview media and record only the
    /// measured commit duration (never preview generation time).
    pub async fn commit_revision_only(&self, revision: Revision) -> anyhow::Result<u64> {
        let revision_id = revision.id;
        let started = self.clock.now_ms();
        self.workspace.save_revision_only(revision).await?;
        let finished = self.clock.now_ms();
        let elapsed_ms = finished.saturating_sub(started);
        self.workspace
            .update(|project| project.set_commit_elapsed_ms(revision_id, elapsed_ms))
            .await?;
        Ok(elapsed_ms)
    }

    /// Create a new pending preview task bound only to `revision_id`.
    pub async fn submit(&self, revision_id: Uuid) -> anyhow::Result<PreviewTask> {
        let now = self.clock.now_ms();
        self.workspace
            .update(|project| {
                project.revision(revision_id)?;
                anyhow::ensure!(
                    project
                        .preview_tasks
                        .get(&revision_id)
                        .is_none_or(|task| !task.state.is_active()),
                    "该版本已有进行中的预览任务"
                );
                enqueue_task(project, revision_id, now)
            })
            .await
    }

    /// Retry a failed preview for the same revision with a new generation and
    /// task id. No revision is created or modified. A Playable task whose
    /// `preview.mp4` disappeared is also eligible for retry.
    pub async fn retry(&self, revision_id: Uuid) -> anyhow::Result<PreviewTask> {
        let now = self.clock.now_ms();
        let preview_path = self.workspace.revision_dir(revision_id).join("preview.mp4");
        self.workspace
            .update(|project| {
                project.revision(revision_id)?;
                let failed = match project.preview_tasks.get(&revision_id) {
                    Some(task) => match task.state {
                        PreviewTaskState::Failed => true,
                        PreviewTaskState::Playable => !preview_path.is_file(),
                        PreviewTaskState::Pending | PreviewTaskState::Generating => false,
                    },
                    None => project
                        .previews
                        .get(&revision_id)
                        .is_some_and(|status| status.state == crate::project::PreviewState::Failed),
                };
                anyhow::ensure!(failed, "只有失败的预览任务可以重试");
                enqueue_task(project, revision_id, now)
            })
            .await
    }

    /// Move the latest task from Pending to Generating.
    pub async fn start(&self, handle: PreviewTaskHandle) -> anyhow::Result<PreviewTaskOutcome> {
        let now = self.clock.now_ms();
        self.workspace
            .update(|project| {
                let Some(task) = project.preview_tasks.get_mut(&handle.revision_id) else {
                    return Ok(PreviewTaskOutcome::Stale);
                };
                if !matches(task, handle) || task.state != PreviewTaskState::Pending {
                    return Ok(PreviewTaskOutcome::Stale);
                }
                task.state = PreviewTaskState::Generating;
                task.started_at_ms = Some(now);
                project.set_preview_status(handle.revision_id, PreviewStatus::generating())?;
                Ok(PreviewTaskOutcome::Applied)
            })
            .await
    }

    /// Record a structured failure for the latest active task generation.
    /// Revisions, `current`, turns, and other revisions' previews are untouched.
    pub async fn fail(
        &self,
        handle: PreviewTaskHandle,
        error: PreviewError,
    ) -> anyhow::Result<PreviewTaskOutcome> {
        let now = self.clock.now_ms();
        self.workspace
            .update(|project| apply_failure(project, handle, &error, now))
            .await
    }

    /// Install a staged preview for the latest active task generation and mark
    /// the bound revision Playable. Stale or late results return `Stale` without
    /// touching files, state, `current`, or other revisions. Completion failures
    /// (missing preview output or install I/O errors) mark the current matching
    /// task Failed so the caller can retry.
    pub async fn complete(
        &self,
        handle: PreviewTaskHandle,
        staged: tempfile::TempDir,
    ) -> anyhow::Result<PreviewTaskOutcome> {
        let current = self.task(handle.revision_id).await;
        match current {
            None => return Ok(PreviewTaskOutcome::Stale),
            Some(task) if !matches(&task, handle) => return Ok(PreviewTaskOutcome::Stale),
            Some(task) if task.state == PreviewTaskState::Pending => {
                anyhow::bail!("预览任务尚未开始")
            }
            Some(task) if task.state == PreviewTaskState::Generating => {}
            Some(_) => return Ok(PreviewTaskOutcome::Stale),
        }

        let staged_movie = staged.path().join("preview.mp4");
        let valid_staged_movie = fs::symlink_metadata(&staged_movie)
            .is_ok_and(|metadata| metadata.file_type().is_file());
        if !valid_staged_movie {
            let message = "预览任务结果缺少普通文件 preview.mp4";
            let error = PreviewError::new("preview_output_missing", message);
            let now = self.clock.now_ms();
            return self
                .completion_failure(handle, error, anyhow::anyhow!(message), now)
                .await;
        }

        let destination = self.workspace.revision_dir(handle.revision_id);
        let PreparedPreview { dir: prepared_dir, destination_existed } =
            match prepare_preview_dir(staged.path(), &destination) {
                Ok(prepared) => prepared,
                Err(error) => {
                    let preview_error =
                        PreviewError::new("preview_install_failed", format!("{error:#}"));
                    let now = self.clock.now_ms();
                    return self
                        .completion_failure(handle, preview_error, error, now)
                        .await;
                }
            };
        let now = self.clock.now_ms();
        let mut installed = false;
        let mut backup: Option<PathBuf> = None;
        let result = self
            .workspace
            .update(|project| {
                project.revision(handle.revision_id)?;
                let elapsed = {
                    let Some(task) = project.preview_tasks.get(&handle.revision_id) else {
                        return Ok(PreviewTaskOutcome::Stale);
                    };
                    if !matches(task, handle) {
                        return Ok(PreviewTaskOutcome::Stale);
                    }
                    match task.state {
                        PreviewTaskState::Pending => anyhow::bail!("预览任务尚未开始"),
                        PreviewTaskState::Generating => {}
                        PreviewTaskState::Playable | PreviewTaskState::Failed => {
                            return Ok(PreviewTaskOutcome::Stale);
                        }
                    }
                    let started = task.started_at_ms.context("预览任务缺少开始时间")?;
                    now.saturating_sub(started)
                };
                anyhow::ensure!(
                    destination.exists() == destination_existed,
                    "预览目录在安装期间发生变化"
                );
                if destination_existed {
                    let backup_path = destination
                        .parent()
                        .context("预览目录缺少父目录")?
                        .join(format!(".preview-backup-{}", Uuid::new_v4()));
                    fs::rename(&destination, &backup_path).context("无法备份旧预览目录")?;
                    if let Err(error) = fs::rename(prepared_dir.path(), &destination) {
                        let _ = fs::rename(&backup_path, &destination);
                        return Err(error).context("无法安装新预览目录");
                    }
                    backup = Some(backup_path);
                } else {
                    fs::rename(prepared_dir.path(), &destination).context("无法安装预览目录")?;
                }
                installed = true;
                if let Some(task) = project.preview_tasks.get_mut(&handle.revision_id) {
                    task.state = PreviewTaskState::Playable;
                    task.finished_at_ms = Some(now);
                    task.error = None;
                    task.preview_elapsed_ms = Some(elapsed);
                }
                project.set_preview_status(handle.revision_id, PreviewStatus::playable())?;
                project.set_preview_elapsed_ms(handle.revision_id, elapsed)?;
                Ok(PreviewTaskOutcome::Applied)
            })
            .await;

        match result {
            Ok(PreviewTaskOutcome::Applied) => {
                let _ = prepared_dir.keep();
                if let Some(backup) = backup {
                    let _ = fs::remove_dir_all(backup);
                }
                Ok(PreviewTaskOutcome::Applied)
            }
            Ok(PreviewTaskOutcome::Stale) => Ok(PreviewTaskOutcome::Stale),
            Err(error) => {
                if installed {
                    let _ = fs::remove_dir_all(&destination);
                    if let Some(backup) = backup {
                        if let Err(restore) = fs::rename(&backup, &destination) {
                            eprintln!(
                                "Cutline: 无法恢复旧预览目录 {}: {restore}",
                                destination.display()
                            );
                        }
                    }
                }
                let preview_error =
                    PreviewError::new("preview_install_failed", format!("{error:#}"));
                self.completion_failure(handle, preview_error, error, now).await
            }
        }
    }

    async fn completion_failure(
        &self,
        handle: PreviewTaskHandle,
        error: PreviewError,
        cause: anyhow::Error,
        now: u64,
    ) -> anyhow::Result<PreviewTaskOutcome> {
        let outcome = self
            .workspace
            .update(|project| apply_failure(project, handle, &error, now))
            .await?;
        match outcome {
            PreviewTaskOutcome::Applied => Err(cause),
            PreviewTaskOutcome::Stale => Ok(PreviewTaskOutcome::Stale),
        }
    }

    /// Run an injected preview generator for a submitted task. The generator is
    /// not called when the task is already stale; returned errors, panics, and
    /// completion failures become Failed records (including structured reason
    /// and measured preview duration).
    pub async fn run_task<F, Fut>(
        &self,
        handle: PreviewTaskHandle,
        generator: F,
    ) -> anyhow::Result<PreviewTaskOutcome>
    where
        F: FnOnce(PreviewTaskHandle) -> Fut,
        Fut: std::future::Future<Output = Result<tempfile::TempDir, PreviewError>>,
    {
        if self.start(handle).await? == PreviewTaskOutcome::Stale {
            return Ok(PreviewTaskOutcome::Stale);
        }
        let future = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            generator(handle)
        })) {
            Ok(future) => future,
            Err(payload) => return self.fail_panicked_generator(handle, payload).await,
        };
        match (CatchUnwind { future }).await {
            Ok(Ok(staged)) => self.complete(handle, staged).await,
            Ok(Err(error)) => self.fail(handle, error).await,
            Err(payload) => self.fail_panicked_generator(handle, payload).await,
        }
    }

    async fn fail_panicked_generator(
        &self,
        handle: PreviewTaskHandle,
        payload: Box<dyn Any + Send>,
    ) -> anyhow::Result<PreviewTaskOutcome> {
        let error = panic_error(payload);
        let outcome = self.fail(handle, error.clone()).await?;
        match outcome {
            PreviewTaskOutcome::Applied => Err(anyhow::anyhow!("{}", error.message)),
            PreviewTaskOutcome::Stale => Ok(PreviewTaskOutcome::Stale),
        }
    }
}

fn matches(task: &PreviewTask, handle: PreviewTaskHandle) -> bool {
    task.task_id == handle.task_id
        && task.revision_id == handle.revision_id
        && task.generation == handle.generation
}

fn enqueue_task(project: &mut Project, revision_id: Uuid, now: u64) -> anyhow::Result<PreviewTask> {
    let generation = project
        .preview_tasks
        .get(&revision_id)
        .map(|task| task.generation)
        .unwrap_or(0)
        .checked_add(1)
        .context("预览任务代次已耗尽")?;
    let task = PreviewTask {
        task_id: Uuid::new_v4(),
        revision_id,
        generation,
        state: PreviewTaskState::Pending,
        created_at_ms: now,
        started_at_ms: None,
        finished_at_ms: None,
        error: None,
        preview_elapsed_ms: None,
    };
    project.set_preview_status(revision_id, PreviewStatus::pending())?;
    project.clear_preview_elapsed_ms(revision_id)?;
    project.preview_tasks.insert(revision_id, task.clone());
    Ok(task)
}

/// Apply a failure only when the handle still matches the latest active task.
/// Task state, Project.previews, and timings are updated together.
fn apply_failure(
    project: &mut Project,
    handle: PreviewTaskHandle,
    error: &PreviewError,
    now: u64,
) -> anyhow::Result<PreviewTaskOutcome> {
    let elapsed = {
        let Some(task) = project.preview_tasks.get_mut(&handle.revision_id) else {
            return Ok(PreviewTaskOutcome::Stale);
        };
        if !matches(task, handle) || !task.state.is_active() {
            return Ok(PreviewTaskOutcome::Stale);
        }
        let elapsed = task.started_at_ms.map(|started| now.saturating_sub(started));
        task.state = PreviewTaskState::Failed;
        task.finished_at_ms = Some(now);
        task.error = Some(error.clone());
        task.preview_elapsed_ms = elapsed;
        elapsed
    };
    project.set_preview_status(handle.revision_id, PreviewStatus::failed(error.clone()))?;
    match elapsed {
        Some(elapsed) => project.set_preview_elapsed_ms(handle.revision_id, elapsed)?,
        None => project.clear_preview_elapsed_ms(handle.revision_id)?,
    }
    Ok(PreviewTaskOutcome::Applied)
}

struct CatchUnwind<F> {
    future: F,
}

impl<F: std::future::Future> std::future::Future for CatchUnwind<F> {
    type Output = Result<F::Output, Box<dyn Any + Send>>;

    fn poll(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        // `future` is structurally pinned inside this wrapper and never moved.
        let future = unsafe { Pin::new_unchecked(&mut self.get_unchecked_mut().future) };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| future.poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Err(payload) => Poll::Ready(Err(payload)),
        }
    }
}

fn panic_error(payload: Box<dyn Any + Send>) -> PreviewError {
    let detail = payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "未知错误".into());
    PreviewError::new(
        "preview_generator_panicked",
        format!("预览生成器异常退出：{detail}"),
    )
}

struct PreparedPreview {
    dir: tempfile::TempDir,
    destination_existed: bool,
}

/// Build a complete replacement directory beside the revision directory while
/// holding no project state lock. The final state update swaps it into place.
fn prepare_preview_dir(staged: &Path, destination: &Path) -> anyhow::Result<PreparedPreview> {
    let parent = destination.parent().context("预览目录缺少父目录")?;
    fs::create_dir_all(parent).context("无法创建版本目录")?;
    let destination_existed = destination.exists();
    if destination_existed {
        anyhow::ensure!(destination.is_dir(), "预览安装目标不是目录");
    }
    let dir = tempfile::Builder::new()
        .prefix(".preview-install-")
        .tempdir_in(parent)?;
    if destination_existed {
        copy_tree(destination, dir.path())?;
    }
    for entry in fs::read_dir(staged)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let target = dir.path().join(entry.file_name());
        if target.exists() {
            let metadata = fs::symlink_metadata(&target)?;
            anyhow::ensure!(
                metadata.file_type().is_file(),
                "预览安装目标不是普通文件：{}",
                entry.file_name().to_string_lossy()
            );
            fs::remove_file(&target)?;
        }
        copy_file_synced(&entry.path(), &target)?;
    }
    if let Ok(directory) = fs::File::open(dir.path()) {
        let _ = directory.sync_all();
    }
    Ok(PreparedPreview { dir, destination_existed })
}

fn copy_tree(source: &Path, target: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let destination = target.join(entry.file_name());
        if file_type.is_dir() {
            fs::create_dir(&destination)?;
            copy_tree(&entry.path(), &destination)?;
        } else if file_type.is_file() {
            copy_file_synced(&entry.path(), &destination)?;
        } else {
            anyhow::bail!(
                "预览目录包含不支持的文件类型：{}",
                entry.file_name().to_string_lossy()
            );
        }
    }
    Ok(())
}

fn copy_file_synced(source: &Path, target: &Path) -> anyhow::Result<()> {
    let mut input = fs::File::open(source)?;
    let mut output = fs::File::create(target)?;
    io::copy(&mut input, &mut output)?;
    output.sync_all()?;
    Ok(())
}
